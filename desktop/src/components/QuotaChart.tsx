import React, { useEffect, useMemo, useRef, useState } from "react";
import type { AppLang, BucketDebitEvent, HistorySeriesPoint } from "../types";
import { useI18n } from "../i18n";

export type AxisMode = "reset_split" | "reset_align" | "unified";

export interface PoolMeta {
  name: string;
  remPct: number | null;
  ratePctPerH: number;
  resetUnix: number | null;
}

interface QuotaChartProps {
  series: HistorySeriesPoint[];
  bucketEvents?: BucketDebitEvent[];
  axisMode: AxisMode;
  rangeFrom: number;
  rangeTo: number;
  nowUnix: number;
  onZoomRange?: (fromUnix: number, toUnix: number) => void;
  pools: { codex: PoolMeta; gemini: PoolMeta; claude: PoolMeta };
  lang?: AppLang;
}

type ViewMode = "buckets" | "overlay";
type BucketDensity = "ultra" | "fine" | "std";

interface AggregatedBucket {
  t0: number;
  t1: number;
  totalBp: number;
  calls: number;
  concurrency: number;
  callsByFam: Record<string, number>;
  bpByFam: Record<string, number>;
}

const KNOWN_FAMILY_COLORS: Record<string, string> = {
  "6.3-Astra": "#3B82F6",
  "6.2-Astra": "#60A5FA",
  "6.2-Sol": "#06B6D4",
  "6.1-Terra": "#818CF8",
  "6.1-Sol": "#38BDF8",
  "GPT-5": "#22D3EE",
  "GPT-4.1": "#60A5FA",
  "G4-Neon": "#10B981",
  "G4-Carbon": "#A855F7",
  "G4-Hydrogen": "#14B8A6",
  "G-2.5-Pro": "#34D399",
  "Orchestrator": "#F59E0B",
  "Flash": "#2DD4BF",
  "Opus": "#F97316",
  "Sonnet": "#FB923C",
  "Haiku": "#FBBF24",
};

const FALLBACK_PALETTE = [
  "#38BDF8",
  "#34D399",
  "#A78BFA",
  "#FB923C",
  "#F472B6",
  "#2DD4BF",
  "#FACC15",
  "#818CF8",
];

function modelToFamily(model: string): string {
  const m = (model || "").toLowerCase();
  if (m.includes("6.3") && m.includes("astra")) return "6.3-Astra";
  if (m.includes("6.2") && m.includes("astra")) return "6.2-Astra";
  if (m.includes("6.2") && m.includes("sol")) return "6.2-Sol";
  if (m.includes("6.1") && m.includes("terra")) return "6.1-Terra";
  if (m.includes("6.1") && m.includes("sol")) return "6.1-Sol";
  if (m.includes("neon")) return "G4-Neon";
  if (m.includes("carbon")) return "G4-Carbon";
  if (m.includes("hydrogen")) return "G4-Hydrogen";
  if (m.includes("orchestrator")) return "Orchestrator";
  if (m.includes("2.5-pro")) return "G-2.5-Pro";
  if (m.includes("flash")) return "Flash";
  if (m.includes("opus")) return "Opus";
  if (m.includes("sonnet")) return "Sonnet";
  if (m.includes("haiku")) return "Haiku";
  if (m === "gpt-5" || m.startsWith("gpt-5-")) return "GPT-5";
  if (m === "gpt-4.1" || m.startsWith("gpt-4.1-")) return "GPT-4.1";
  if (m === "codex") return "Codex";
  if (m === "gemini") return "Gemini";
  const cleaned = (model || "Other")
    .replace(/^gemini-/, "G-")
    .replace(/-(high|medium|low|xhigh|preview|latest)$/i, "");
  // Keep "GPT-" prefix when stripping would leave a bare number (e.g. "gpt-5" -> "GPT-5", never "5")
  const noGpt = cleaned.replace(/^gpt-/i, "");
  const display =
    cleaned.toLowerCase().startsWith("gpt-") && /^\d/.test(noGpt) && !noGpt.includes("-")
      ? `GPT-${noGpt}`
      : cleaned.toLowerCase().startsWith("gpt-")
        ? noGpt
        : cleaned;
  return display.length > 13 ? display.slice(0, 13) : display || "Other";
}

function getFamilyColor(fam: string): string {
  if (KNOWN_FAMILY_COLORS[fam]) return KNOWN_FAMILY_COLORS[fam];
  let h = 0;
  for (let i = 0; i < fam.length; i++) {
    h = (h * 31 + fam.charCodeAt(i)) >>> 0;
  }
  return FALLBACK_PALETTE[h % FALLBACK_PALETTE.length];
}

function chooseBucketSec(spanSec: number, density: BucketDensity): number {
  const maxBuckets = density === "ultra" ? 210 : density === "fine" ? 135 : 72;
  const candidates =
    density === "ultra"
      ? [30, 60, 120, 180, 300, 600, 900, 1200, 1800, 3600, 7200, 14400, 21600, 43200]
      : [60, 120, 180, 300, 600, 900, 1200, 1800, 3600, 7200, 14400, 21600, 43200, 86400];
  for (const c of candidates) {
    if (spanSec / c <= maxBuckets) return c;
  }
  return 86400;
}

function fmtBucketLabel(sec: number): string {
  if (sec < 60) return `${sec}s`;
  if (sec < 3600) return `${Math.round(sec / 60)}m`;
  if (sec < 86400) return `${(sec / 3600).toFixed(sec % 3600 === 0 ? 0 : 1)}h`;
  return `${Math.round(sec / 86400)}d`;
}

function fmtTimeShort(unixSec: number, spanHours: number): string {
  const d = new Date(unixSec * 1000);
  const hh = String(d.getHours()).padStart(2, "0");
  const mm = String(d.getMinutes()).padStart(2, "0");
  if (spanHours > 30) {
    return `${d.getMonth() + 1}/${d.getDate()} ${hh}:${mm}`;
  }
  return `${hh}:${mm}`;
}

function fmtSpanCompact(fromU: number, toU: number): string {
  const fmt = (u: number) => {
    const d = new Date(u * 1000);
    return `${d.getMonth() + 1}/${d.getDate()} ${String(d.getHours()).padStart(2, "0")}:${String(
      d.getMinutes()
    ).padStart(2, "0")}`;
  };
  return `${fmt(fromU)} → ${fmt(toU)}`;
}

function fmtTimeFull(unixSec: number): string {
  const d = new Date(unixSec * 1000);
  const mm = String(d.getMonth() + 1).padStart(2, "0");
  const dd = String(d.getDate()).padStart(2, "0");
  const hh = String(d.getHours()).padStart(2, "0");
  const mi = String(d.getMinutes()).padStart(2, "0");
  const ss = String(d.getSeconds()).padStart(2, "0");
  return `${mm}-${dd} ${hh}:${mi}:${ss}`;
}

function fmtRemainingCountdown(secLeft: number): string {
  if (secLeft <= 0) return "0h";
  const d = Math.floor(secLeft / 86400);
  const h = Math.round((secLeft % 86400) / 3600);
  if (d > 0) return h > 0 ? `-${d}d${h}h` : `-${d}d`;
  return `-${Math.max(1, h)}h`;
}

function concurrencyHeatColor(norm: number, baseColor: string): string {
  if (norm <= 0.08) return baseColor;
  if (norm < 0.35) return "#38BDF8";
  if (norm < 0.62) return "#E6B84C";
  if (norm < 0.85) return "#F97316";
  return "#EF4444";
}

function aggregatePoolBuckets(
  events: BucketDebitEvent[],
  pool: "codex" | "gemini" | "claude",
  fromUnix: number,
  toUnix: number,
  bucketSec: number
): { buckets: AggregatedBucket[]; families: string[]; maxConc: number; totalCalls: number } {
  const map = new Map<number, AggregatedBucket>();
  const famTotals = new Map<string, number>();
  let totalCalls = 0;

  for (const ev of events) {
    if (ev.pool !== pool) continue;
    if (ev.t < fromUnix - bucketSec || ev.t > toUnix + bucketSec) continue;
    const b0 = Math.floor(ev.t / bucketSec) * bucketSec;
    if (b0 + bucketSec <= fromUnix || b0 >= toUnix) continue;

    let b = map.get(b0);
    if (!b) {
      b = {
        t0: b0,
        t1: b0 + bucketSec,
        totalBp: 0,
        calls: 0,
        concurrency: 0,
        callsByFam: {},
        bpByFam: {},
      };
      map.set(b0, b);
    }
    const fam = modelToFamily(ev.model);
    b.totalBp += Math.max(0, ev.bp || 0);
    b.calls += 1;
    b.concurrency += Math.max(1.0, ev.dur || 6.0) / bucketSec;
    b.callsByFam[fam] = (b.callsByFam[fam] || 0) + 1;
    b.bpByFam[fam] = (b.bpByFam[fam] || 0) + Math.max(0, ev.bp || 0);
    famTotals.set(fam, (famTotals.get(fam) || 0) + 1);
    totalCalls += 1;
  }

  const buckets = Array.from(map.values())
    .filter((b) => b.t1 > fromUnix && b.t0 < toUnix && b.calls > 0)
    .sort((a, b) => a.t0 - b.t0);
  const families = Array.from(famTotals.entries())
    .sort((a, b) => b[1] - a[1])
    .map(([fam]) => fam);
  const maxConc = Math.max(1.0, ...buckets.map((b) => b.concurrency));
  return { buckets, families, maxConc, totalCalls };
}

/**
 * Smooth high-precision official quota pools (Gemini / Claude) without either
 * upward reservation-refund hair OR flat backward-clamped staircases:
 * 1) Prefer authoritative `agy_poll` points when present and deduplicate identical timestamps.
 * 2) Split cleanly at true quota resets (>5% jump) or long offline gaps (>75m).
 * 3) Within each cycle: 5-point median spike killer -> PAVA least-squares non-increasing
 *    regression -> 2-pass triangular smooth preserving endpoints!
 */
function smoothHighPrecisionSeries(
  series: HistorySeriesPoint[],
  getter: (p: HistorySeriesPoint) => number | null | undefined
): Array<{ t: number; v: number }> {
  const pollsByT = new Map<number, number>();
  const allByT = new Map<number, number>();
  for (const p of series) {
    const v = getter(p);
    if (typeof v !== "number" || !Number.isFinite(v)) continue;
    allByT.set(p.t, v);
    if (p.kind === "agy_poll" || p.kind === "server_step" || p.kind === "live_now") {
      pollsByT.set(p.t, v);
    }
  }
  const sourceMap = pollsByT.size >= 4 ? pollsByT : allByT;
  const rawPts = Array.from(sourceMap.entries())
    .map(([t, v]) => ({ t, v }))
    .sort((a, b) => a.t - b.t);
  if (rawPts.length < 3) return rawPts;

  // Split into contiguous reset cycles
  const cycles: Array<Array<{ t: number; v: number }>> = [];
  let cur: Array<{ t: number; v: number }> = [rawPts[0]];
  for (let i = 1; i < rawPts.length; i++) {
    const prev = rawPts[i - 1];
    const p = rawPts[i];
    if (p.v - prev.v > 5.0 || p.t - prev.t > 4500) {
      cycles.push(cur);
      cur = [p];
    } else {
      cur.push(p);
    }
  }
  cycles.push(cur);

  const out: Array<{ t: number; v: number }> = [];
  for (const cyc of cycles) {
    const n = cyc.length;
    if (n < 3) {
      out.push(...cyc);
      continue;
    }
    // 1. 5-point median filter kills single-poll +/-0.5% reservation blips cleanly
    const med = new Float64Array(n);
    for (let i = 0; i < n; i++) {
      const lo = Math.max(0, i - 2);
      const hi = Math.min(n - 1, i + 2);
      const win: number[] = [];
      for (let j = lo; j <= hi; j++) win.push(cyc[j].v);
      win.sort((a, b) => a - b);
      med[i] = win[win.length >> 1];
    }

    // 2. PAVA (Pool-Adjacent-Violators) least-squares optimal non-increasing sequence
    const blocks: Array<{ sum: number; cnt: number }> = [];
    for (let i = 0; i < n; i++) {
      blocks.push({ sum: med[i], cnt: 1 });
      while (blocks.length >= 2) {
        const b2 = blocks[blocks.length - 1];
        const b1 = blocks[blocks.length - 2];
        if (b2.sum / b2.cnt > b1.sum / b1.cnt) {
          b1.sum += b2.sum;
          b1.cnt += b2.cnt;
          blocks.pop();
        } else {
          break;
        }
      }
    }
    let vals = new Float64Array(n);
    let idx = 0;
    for (const b of blocks) {
      const m = b.sum / b.cnt;
      for (let k = 0; k < b.cnt; k++) vals[idx++] = m;
    }

    // 3. 2-pass triangular smooth (strictly preserves monotonicity & endpoints, eliminates flat corners!)
    for (let pass = 0; pass < 2; pass++) {
      const nxt = new Float64Array(vals);
      for (let i = 1; i < n - 1; i++) {
        nxt[i] = 0.25 * vals[i - 1] + 0.5 * vals[i] + 0.25 * vals[i + 1];
      }
      vals = nxt;
    }

    for (let i = 0; i < n; i++) {
      out.push({ t: cyc[i].t, v: vals[i] });
    }
  }
  return out;
}

function sliceForWindow(
  clean: Array<{ t: number; v: number }>,
  fromU: number,
  toU: number,
  nowUnix: number,
  liveRemPct: number | null
): Array<{ t: number; v: number }> {
  const histEnd = Math.min(toU, nowUnix);
  let prior: { t: number; v: number } | null = null;
  const out: Array<{ t: number; v: number }> = [];
  for (const p of clean) {
    if (p.t < fromU) {
      prior = p;
    } else if (p.t <= histEnd) {
      out.push(p);
    }
  }
  if (prior && fromU <= histEnd && fromU - prior.t <= 24 * 3600) {
    out.unshift({ t: fromU, v: prior.v });
  }
  const last = out[out.length - 1];
  if (
    last &&
    nowUnix >= last.t &&
    nowUnix - last.t <= 6 * 3600 &&
    nowUnix >= fromU &&
    nowUnix <= toU
  ) {
    const vNow =
      liveRemPct !== null && Number.isFinite(liveRemPct) ? liveRemPct : last.v;
    if (nowUnix - last.t > 2) {
      out.push({ t: nowUnix, v: Math.min(last.v, vNow) });
    }
  }
  return out;
}

function buildContinuousPath(
  pts: Array<{ t: number; v: number }>,
  toX: (t: number) => number,
  toY: (v: number) => number
): string {
  if (pts.length < 2) return "";
  const cmds: string[] = [];
  for (let i = 0; i < pts.length; i++) {
    const p = pts[i];
    const x = toX(p.t);
    const y = toY(p.v);
    if (i === 0) {
      cmds.push(`M${x.toFixed(1)},${y.toFixed(1)}`);
      continue;
    }
    const prev = pts[i - 1];
    const dt = p.t - prev.t;
    const dv = p.v - prev.v;
    if (dv > 5.0 || dt > 4500 || (dt < 120 && dv < -4.0)) {
      cmds.push(`M${x.toFixed(1)},${y.toFixed(1)}`);
    } else {
      cmds.push(`L${x.toFixed(1)},${y.toFixed(1)}`);
    }
  }
  return cmds.join(" ");
}

function buildColoredSegments(
  pts: Array<{ t: number; v: number }>,
  buckets: AggregatedBucket[],
  maxConc: number,
  baseColor: string
): Array<{ color: string; pts: Array<{ t: number; v: number }> }> {
  if (pts.length < 2) return [];
  const runs: Array<{ color: string; pts: Array<{ t: number; v: number }> }> = [];

  for (let i = 1; i < pts.length; i++) {
    const prev = pts[i - 1];
    const cur = pts[i];
    const dt = cur.t - prev.t;
    const dv = cur.v - prev.v;
    if (dv > 5.0 || dt > 4500 || (dt < 120 && dv < -4.0)) {
      continue;
    }
    const midT = 0.5 * (prev.t + cur.t);
    const bk = buckets.find((b) => midT >= b.t0 && midT < b.t1);
    const norm = bk ? Math.min(1, bk.concurrency / Math.max(1, maxConc)) : 0;
    const color = concurrencyHeatColor(norm, baseColor);
    const last = runs[runs.length - 1];
    if (
      last &&
      last.color === color &&
      Math.abs(last.pts[last.pts.length - 1].t - prev.t) < 1e-3
    ) {
      last.pts.push(cur);
    } else {
      runs.push({ color, pts: [prev, cur] });
    }
  }
  return runs;
}

function buildStaircasePath(
  pts: Array<{ t: number; v: number }>,
  toX: (t: number) => number,
  toY: (v: number) => number
): string {
  if (pts.length < 2) return "";
  const merged: Array<{ t0: number; t1: number; v: number }> = [];
  for (const p of pts) {
    const last = merged[merged.length - 1];
    if (last && Math.abs(last.v - p.v) < 0.01 && p.t - last.t1 <= 4500) {
      last.t1 = p.t;
    } else {
      merged.push({ t0: p.t, t1: p.t, v: p.v });
    }
  }
  const cmds: string[] = [];
  for (let i = 0; i < merged.length; i++) {
    const run = merged[i];
    const x0 = toX(run.t0);
    const x1 = toX(run.t1);
    const y = toY(run.v);
    if (i === 0) {
      cmds.push(`M${x0.toFixed(1)},${y.toFixed(1)}`);
      if (x1 > x0 + 0.2) cmds.push(`H${x1.toFixed(1)}`);
      continue;
    }
    const prev = merged[i - 1];
    if (run.v - prev.v > 5.0 || run.t0 - prev.t1 > 4500) {
      cmds.push(`M${x0.toFixed(1)},${y.toFixed(1)}`);
    } else {
      cmds.push(`H${x0.toFixed(1)}`);
      cmds.push(`V${y.toFixed(1)}`);
    }
    if (x1 > x0 + 0.2) cmds.push(`H${x1.toFixed(1)}`);
  }
  return cmds.join(" ");
}

function computeYDomain(
  pts: Array<{ t: number; v: number }>,
  autoZoom: boolean
): { minY: number; maxY: number } {
  if (!autoZoom || pts.length === 0) return { minY: 0, maxY: 100 };
  let lo = 100;
  let hi = 0;
  for (const p of pts) {
    if (p.v < lo) lo = p.v;
    if (p.v > hi) hi = p.v;
  }
  if (lo >= hi) {
    const pad = 6;
    return {
      minY: Math.max(0, Math.floor(lo - pad)),
      maxY: Math.min(100, Math.ceil(hi + pad)),
    };
  }
  const margin = Math.max(2.0, (hi - lo) * 0.16);
  return {
    minY: Math.max(0, Math.floor((lo - margin) / 2) * 2),
    maxY: Math.min(100, Math.ceil((hi + margin) / 2) * 2),
  };
}

function nearestVal(pts: Array<{ t: number; v: number }>, targetT: number): number | null {
  if (!pts.length) return null;
  let lo = 0;
  let hi = pts.length - 1;
  while (lo < hi) {
    const mid = (lo + hi) >> 1;
    if (pts[mid].t < targetT) lo = mid + 1;
    else hi = mid;
  }
  if (lo > 0 && Math.abs(pts[lo - 1].t - targetT) < Math.abs(pts[lo].t - targetT)) {
    lo -= 1;
  }
  return pts[lo].v;
}

const SEVEN_DAYS = 7 * 86400;

export const QuotaChart: React.FC<QuotaChartProps> = ({
  series,
  bucketEvents = [],
  axisMode,
  rangeFrom,
  rangeTo,
  nowUnix,
  onZoomRange,
  pools,
  lang = "zh",
}) => {
  const { t } = useI18n(lang);
  const isEn = lang === "en";
  const hostRef = useRef<HTMLDivElement | null>(null);
  const [box, setBox] = useState<{ w: number; h: number }>({ w: 960, h: 420 });
  const [viewMode, setViewMode] = useState<ViewMode>("buckets");
  const [density, setDensity] = useState<BucketDensity>("fine");
  const [autoZoom, setAutoZoom] = useState<boolean>(false);
  const [show5h, setShow5h] = useState<boolean>(false);
  const [hoverInfo, setHoverInfo] = useState<{
    laneIdx: number;
    t: number;
    relSecLeft?: number;
  } | null>(null);
  const [dragState, setDragState] = useState<{
    laneIdx: number;
    startX: number;
    curX: number;
  } | null>(null);
  const dragRef = useRef<{ laneIdx: number; startX: number } | null>(null);

  // 1:1 ResizeObserver ensures SVG renders in exact CSS pixels — zero stretched/squished text!
  useEffect(() => {
    const el = hostRef.current;
    if (!el) return;
    const sync = () => {
      const r = el.getBoundingClientRect();
      const nw = Math.max(320, Math.floor(r.width));
      const nh = Math.max(260, Math.floor(r.height));
      setBox((prev) => (prev.w === nw && prev.h === nh ? prev : { w: nw, h: nh }));
    };
    sync();
    const ro = new ResizeObserver(sync);
    ro.observe(el);
    return () => ro.disconnect();
  }, []);

  // Pre-clean full series once per series update
  const cleanCodex = useMemo(
    () =>
      series
        .filter((p) => typeof p.codexSmoothPct === "number" && Number.isFinite(p.codexSmoothPct))
        .map((p) => ({ t: p.t, v: p.codexSmoothPct! })),
    [series]
  );
  const cleanCodexStep = useMemo(
    () =>
      series
        .filter((p) => typeof p.codexServerPct === "number" && Number.isFinite(p.codexServerPct))
        .map((p) => ({ t: p.t, v: p.codexServerPct! })),
    [series]
  );
  const cleanGemini = useMemo(
    () => smoothHighPrecisionSeries(series, (p) => p.geminiWeeklyPct),
    [series]
  );
  const cleanGemini5h = useMemo(
    () =>
      series
        .filter((p) => typeof p.gemini5hPct === "number" && Number.isFinite(p.gemini5hPct))
        .map((p) => ({ t: p.t, v: p.gemini5hPct! })),
    [series]
  );
  const cleanClaude = useMemo(
    () => smoothHighPrecisionSeries(series, (p) => p.claudeWeeklyPct),
    [series]
  );

  // Resolve per-lane `[from, to]` domains according to `axisMode`
  const domains = useMemo(() => {
    const uFrom = Math.min(rangeFrom, rangeTo - 300);
    const uTo = Math.max(rangeTo, uFrom + 300);
    const makeCycle = (resetU: number | null) => {
      if (resetU && resetU > nowUnix - 86400) {
        return { from: resetU - SEVEN_DAYS, to: resetU };
      }
      return { from: nowUnix - SEVEN_DAYS, to: nowUnix };
    };
    if (axisMode === "reset_split" || axisMode === "reset_align") {
      return {
        codex: makeCycle(pools.codex.resetUnix),
        gemini: makeCycle(pools.gemini.resetUnix),
        claude: makeCycle(pools.claude.resetUnix),
      };
    }
    return {
      codex: { from: uFrom, to: uTo },
      gemini: { from: uFrom, to: uTo },
      claude: { from: uFrom, to: uTo },
    };
  }, [axisMode, rangeFrom, rangeTo, nowUnix, pools]);

  const refSpanSec = Math.max(300, domains.codex.to - domains.codex.from);
  const bucketSec = useMemo(() => chooseBucketSec(refSpanSec, density), [refSpanSec, density]);

  const codexPts = useMemo(
    () => sliceForWindow(cleanCodex, domains.codex.from, domains.codex.to, nowUnix, pools.codex.remPct),
    [cleanCodex, domains.codex, nowUnix, pools.codex.remPct]
  );
  const codexStepPts = useMemo(
    () => sliceForWindow(cleanCodexStep, domains.codex.from, domains.codex.to, nowUnix, null),
    [cleanCodexStep, domains.codex, nowUnix]
  );
  const geminiPts = useMemo(
    () => sliceForWindow(cleanGemini, domains.gemini.from, domains.gemini.to, nowUnix, pools.gemini.remPct),
    [cleanGemini, domains.gemini, nowUnix, pools.gemini.remPct]
  );
  const gemini5hPts = useMemo(
    () => sliceForWindow(cleanGemini5h, domains.gemini.from, domains.gemini.to, nowUnix, null),
    [cleanGemini5h, domains.gemini, nowUnix]
  );
  const claudePts = useMemo(
    () => sliceForWindow(cleanClaude, domains.claude.from, domains.claude.to, nowUnix, pools.claude.remPct),
    [cleanClaude, domains.claude, nowUnix, pools.claude.remPct]
  );

  const codexBk = useMemo(
    () => aggregatePoolBuckets(bucketEvents, "codex", domains.codex.from, domains.codex.to, bucketSec),
    [bucketEvents, domains.codex, bucketSec]
  );
  const geminiBk = useMemo(
    () => aggregatePoolBuckets(bucketEvents, "gemini", domains.gemini.from, domains.gemini.to, bucketSec),
    [bucketEvents, domains.gemini, bucketSec]
  );
  const claudeBk = useMemo(
    () => aggregatePoolBuckets(bucketEvents, "claude", domains.claude.from, domains.claude.to, bucketSec),
    [bucketEvents, domains.claude, bucketSec]
  );

  const sharedMaxConc = Math.max(1.0, codexBk.maxConc, geminiBk.maxConc, claudeBk.maxConc);
  const hasClaude = claudePts.length > 0 || claudeBk.buckets.length > 0 || pools.claude.remPct !== null;

  const W = box.w;
  const H = box.h;
  const padL = 46;
  const padR = 16;
  const padT = 4;
  const padB = axisMode === "reset_split" && viewMode === "buckets" ? 6 : 24;
  const plotW = Math.max(180, W - padL - padR);

  const lanes = useMemo(() => {
    const innerH = Math.max(180, H - padT - padB);
    const gap = 8;
    const subAxisH = axisMode === "reset_split" ? 16 : 0;
    const headerH = 22;

    const specs = [
      {
        id: "codex" as const,
        meta: pools.codex,
        tag: "GPT",
        color: "#4EA8DE",
        domain: domains.codex,
        pts: codexPts,
        stepPts: codexStepPts,
        sub5hPts: [] as Array<{ t: number; v: number }>,
        bk: codexBk,
        weight: hasClaude ? (claudeBk.buckets.length > 0 ? 0.35 : 0.39) : 0.5,
      },
      {
        id: "gemini" as const,
        meta: pools.gemini,
        tag: "GEM",
        color: "#3DD598",
        domain: domains.gemini,
        pts: geminiPts,
        stepPts: [] as Array<{ t: number; v: number }>,
        sub5hPts: gemini5hPts,
        bk: geminiBk,
        weight: hasClaude ? (claudeBk.buckets.length > 0 ? 0.35 : 0.39) : 0.5,
      },
      ...(hasClaude
        ? [
            {
              id: "claude" as const,
              meta: pools.claude,
              tag: "CLD",
              color: "#E58E52",
              domain: domains.claude,
              pts: claudePts,
              stepPts: [] as Array<{ t: number; v: number }>,
              sub5hPts: [] as Array<{ t: number; v: number }>,
              bk: claudeBk,
              weight: claudeBk.buckets.length > 0 ? 0.30 : 0.22,
            },
          ]
        : []),
    ];

    const availH = innerH - gap * (specs.length - 1);
    let curY = padT;
    return specs.map((sp, i) => {
      const h =
        i === specs.length - 1
          ? Math.max(60, padT + innerH - curY)
          : Math.max(60, Math.round(availH * sp.weight));
      const y0 = curY;
      const plotY0 = y0 + headerH;
      const plotY1 = y0 + h - subAxisH;
      const plotH = Math.max(24, plotY1 - plotY0);
      curY += h + gap;
      const span = Math.max(300, sp.domain.to - sp.domain.from);
      const toX = (u: number) => padL + ((u - sp.domain.from) / span) * plotW;
      const toT = (x: number) => sp.domain.from + ((x - padL) / plotW) * span;
      return { ...sp, y0, h, headerH, subAxisH, plotY0, plotY1, plotH, span, toX, toT };
    });
  }, [
    H,
    padT,
    padB,
    plotW,
    axisMode,
    hasClaude,
    pools,
    domains,
    codexPts,
    codexStepPts,
    geminiPts,
    gemini5hPts,
    claudePts,
    codexBk,
    geminiBk,
    claudeBk,
  ]);

  const sharedTicks = useMemo(() => {
    const tickCount = Math.max(4, Math.min(8, Math.floor(plotW / 120)));
    if (axisMode === "reset_align") {
      // Relative countdown ticks from -7d -> 0h
      const arr: Array<{ frac: number; label: string }> = [];
      for (let i = 0; i <= tickCount; i++) {
        const frac = i / tickCount;
        const secLeft = SEVEN_DAYS * (1 - frac);
        arr.push({ frac, label: i === tickCount ? (isEn ? "Reset" : "重置") : fmtRemainingCountdown(secLeft) });
      }
      return arr;
    }
    const dom = domains.codex;
    const sp = Math.max(300, dom.to - dom.from);
    const arr: Array<{ frac: number; label: string }> = [];
    for (let i = 0; i <= tickCount; i++) {
      const frac = i / tickCount;
      arr.push({ frac, label: fmtTimeShort(dom.from + sp * frac, sp / 3600) });
    }
    return arr;
  }, [axisMode, domains.codex, plotW, isEn]);

  const findLaneIdx = (my: number) => {
    for (let i = 0; i < lanes.length; i++) {
      if (my >= lanes[i].y0 && my <= lanes[i].y0 + lanes[i].h) return i;
    }
    return 0;
  };

  const handlePointerDown = (e: React.PointerEvent<SVGSVGElement>) => {
    if (e.button !== 0 || !onZoomRange) return;
    const rect = e.currentTarget.getBoundingClientRect();
    const mx = e.clientX - rect.left;
    const my = e.clientY - rect.top;
    if (mx >= padL && mx <= padL + plotW) {
      e.currentTarget.setPointerCapture(e.pointerId);
      const laneIdx = viewMode === "buckets" ? findLaneIdx(my) : 0;
      dragRef.current = { laneIdx, startX: mx };
      setDragState({ laneIdx, startX: mx, curX: mx });
    }
  };

  const handlePointerMove = (e: React.PointerEvent<SVGSVGElement>) => {
    const rect = e.currentTarget.getBoundingClientRect();
    const mx = e.clientX - rect.left;
    const my = e.clientY - rect.top;
    const clampedX = Math.max(padL, Math.min(padL + plotW, mx));
    if (dragRef.current !== null) {
      setDragState({ laneIdx: dragRef.current.laneIdx, startX: dragRef.current.startX, curX: clampedX });
    }
    if (mx >= padL && mx <= padL + plotW) {
      const laneIdx = dragRef.current?.laneIdx ?? (viewMode === "buckets" ? findLaneIdx(my) : 0);
      const lane = lanes[laneIdx] || lanes[0];
      const hoveredT = lane.toT(clampedX);
      const relSecLeft = axisMode === "reset_align" ? lane.domain.to - hoveredT : undefined;
      setHoverInfo({ laneIdx, t: hoveredT, relSecLeft });
    } else if (dragRef.current === null) {
      setHoverInfo(null);
    }
  };

  const handlePointerUp = (e: React.PointerEvent<SVGSVGElement>) => {
    if (dragRef.current !== null) {
      const rect = e.currentTarget.getBoundingClientRect();
      const mx = Math.max(padL, Math.min(padL + plotW, e.clientX - rect.left));
      const { laneIdx, startX } = dragRef.current;
      const a = Math.min(startX, mx);
      const b = Math.max(startX, mx);
      dragRef.current = null;
      setDragState(null);
      if (b - a >= 14 && onZoomRange) {
        const lane = lanes[laneIdx] || lanes[0];
        const nextFrom = Math.round(lane.toT(a));
        const nextTo = Math.round(lane.toT(b));
        if (nextTo - nextFrom >= 300) {
          onZoomRange(nextFrom, nextTo);
        }
      }
    }
  };

  // Overlay mode domain
  const overlayDomain = useMemo(() => {
    const all = [...codexPts, ...geminiPts, ...claudePts];
    return computeYDomain(all, autoZoom);
  }, [codexPts, geminiPts, claudePts, autoZoom]);

  const tooltipData = useMemo(() => {
    if (!hoverInfo) return null;
    const evalLane = (lane: (typeof lanes)[number]) => {
      const tAt =
        axisMode === "reset_align" && hoverInfo.relSecLeft !== undefined
          ? lane.domain.to - hoverInfo.relSecLeft
          : hoverInfo.t;
      const isFuture = tAt > nowUnix + 30;
      let val: number | null = null;
      if (isFuture && lane.meta.remPct !== null && lane.meta.ratePctPerH > 0) {
        val = Math.max(0, lane.meta.remPct - lane.meta.ratePctPerH * ((tAt - nowUnix) / 3600));
      } else if (!isFuture) {
        val = nearestVal(lane.pts, tAt);
      }
      const bk = !isFuture ? lane.bk.buckets.find((b) => tAt >= b.t0 && tAt < b.t1) || null : null;
      return { lane, tAt, isFuture, val, bk };
    };
    const items = lanes.map(evalLane);
    const activeLane = lanes[hoverInfo.laneIdx] || lanes[0];
    const anchorX =
      axisMode === "reset_align" && hoverInfo.relSecLeft !== undefined
        ? padL + (1 - hoverInfo.relSecLeft / SEVEN_DAYS) * plotW
        : activeLane.toX(hoverInfo.t);
    return { items, anchorX, primaryT: hoverInfo.t, relSecLeft: hoverInfo.relSecLeft };
  }, [hoverInfo, lanes, axisMode, nowUnix, padL, plotW]);

  const noData = codexPts.length < 2 && geminiPts.length < 2 && claudePts.length < 2;

  return (
    <div className="flex flex-col flex-1 min-h-0 gap-2">
      {/* Compact Chart Control Bar */}
      <div className="flex items-center justify-between gap-2 flex-wrap shrink-0">
        <div className="flex items-center gap-1.5 flex-wrap">
          <div className="flex items-center bg-[#0E1014] border border-white/[0.08] rounded-[4px] p-0.5 text-[10.5px] font-mono">
            {(
              [
                ["buckets", isEn ? "Buckets" : "分桶泳道"],
                ["overlay", isEn ? "Overlay" : "叠加曲线"],
              ] as const
            ).map(([m, lbl]) => (
              <button
                key={m}
                type="button"
                onClick={() => setViewMode(m)}
                className={`px-2 py-0.5 rounded-[3px] cursor-pointer transition-colors ${
                  viewMode === m
                    ? "bg-[#1D2129] text-[#E6B84C] font-semibold"
                    : "text-[#7D8799] hover:text-[#EDF0F5]"
                }`}
              >
                {lbl}
              </button>
            ))}
          </div>

          {viewMode === "buckets" && (
            <div className="flex items-center bg-[#0E1014] border border-white/[0.08] rounded-[4px] p-0.5 text-[10.5px] font-mono">
              {(
                [
                  ["ultra", isEn ? "Ultra" : "极细"],
                  ["fine", isEn ? "Fine" : "细桶"],
                  ["std", isEn ? "Std" : "标准"],
                ] as const
              ).map(([d, lbl]) => (
                <button
                  key={d}
                  type="button"
                  onClick={() => setDensity(d)}
                  className={`px-1.5 py-0.5 rounded-[3px] cursor-pointer transition-colors ${
                    density === d
                      ? "bg-[#1D2129] text-[#EDF0F5] font-semibold"
                      : "text-[#6E788A] hover:text-[#CBD3E1]"
                  }`}
                >
                  {lbl}
                </button>
              ))}
              <span className="px-1.5 text-[#E6B84C] tabular-nums">
                {fmtBucketLabel(bucketSec)}
              </span>
            </div>
          )}

          <button
            type="button"
            onClick={() => setShow5h((v) => !v)}
            className={`px-2 py-0.5 text-[10.5px] font-mono rounded-[4px] border cursor-pointer transition-colors ${
              show5h
                ? "bg-[#3DD598]/15 text-[#7CE5BA] border-[#3DD598]/35"
                : "bg-[#12151B] text-[#7D8799] border-white/[0.07] hover:text-[#EDF0F5]"
            }`}
          >
            5h
          </button>
        </div>

        <div className="flex items-center gap-2">
          <span className="text-[10.5px] font-mono text-[#6E788A] hidden sm:inline">
            {isEn ? "Drag plot to zoom" : "框选画布缩放"}
          </span>
          <button
            type="button"
            onClick={() => setAutoZoom((z) => !z)}
            className={`px-2 py-0.5 text-[10.5px] font-medium rounded-[4px] border transition-colors cursor-pointer ${
              autoZoom
                ? "bg-[#E6B84C]/15 text-[#E6B84C] border-[#E6B84C]/40"
                : "bg-[#15181E] text-[#9AA3B2] border-white/[0.08] hover:text-[#EDF0F5]"
            }`}
          >
            {autoZoom ? t.yAxisAuto : t.yAxisFull}
          </button>
        </div>
      </div>

      {/* Responsive 1:1 Pixel SVG Plot Container (fills all available viewport height!) */}
      <div ref={hostRef} className="relative flex-1 min-h-[300px] w-full">
        {noData ? (
          <div className="w-full h-full flex items-center justify-center text-[12px] text-[#7E889E] bg-[#0E1014] rounded-[4px] border border-white/[0.05]">
            {t.noChartData}
          </div>
        ) : (
          <svg
            width={W}
            height={H}
            viewBox={`0 0 ${W} ${H}`}
            className="w-full h-full block select-none cursor-crosshair"
            style={{ touchAction: "none" }}
            onPointerDown={handlePointerDown}
            onPointerMove={handlePointerMove}
            onPointerUp={handlePointerUp}
            onPointerLeave={() => {
              if (dragRef.current === null) setHoverInfo(null);
            }}
          >
            <rect x={0} y={0} width={W} height={H} fill="#0E1014" rx={4} />

            {viewMode === "buckets" ? (
              <>
                {lanes.map((lane, laneIdx) => {
                  const dom = computeYDomain(lane.pts, autoZoom);
                  const toY = (v: number) =>
                    lane.plotY0 +
                    (1 -
                      (Math.max(dom.minY, Math.min(dom.maxY, v)) - dom.minY) /
                        Math.max(0.5, dom.maxY - dom.minY)) *
                      lane.plotH;
                  const yTicks = [dom.minY, (dom.minY + dom.maxY) / 2, dom.maxY];
                  const coloredRuns = buildColoredSegments(
                    lane.pts,
                    lane.bk.buckets,
                    sharedMaxConc,
                    lane.color
                  );
                  const stepPath =
                    lane.stepPts.length >= 2
                      ? buildStaircasePath(lane.stepPts, lane.toX, toY)
                      : "";
                  const sub5hPath =
                    show5h && lane.sub5hPts.length >= 2
                      ? buildContinuousPath(lane.sub5hPts, lane.toX, toY)
                      : "";

                  const nowInLane = nowUnix >= lane.domain.from && nowUnix <= lane.domain.to;
                  const xNow = lane.toX(nowUnix);
                  const futureShadeX = Math.max(padL, Math.min(padL + plotW, xNow));
                  const hasFuture = nowUnix < lane.domain.to - 60;

                  // Future forecast dashed line from `nowUnix` to `lane.domain.to`
                  let forecastD = "";
                  if (
                    hasFuture &&
                    nowInLane &&
                    lane.meta.remPct !== null &&
                    lane.meta.ratePctPerH > 0.005
                  ) {
                    const tEnd = lane.domain.to;
                    const remEnd = Math.max(
                      0,
                      lane.meta.remPct - lane.meta.ratePctPerH * ((tEnd - nowUnix) / 3600)
                    );
                    forecastD = `M${xNow.toFixed(1)},${toY(lane.meta.remPct).toFixed(1)} L${lane
                      .toX(tEnd)
                      .toFixed(1)},${toY(remEnd).toFixed(1)}`;
                  }

                  // Hover X for THIS lane (strictly clipped to [plotY0..plotY1] — NEVER crosses header!)
                  let laneHoverX: number | null = null;
                  let laneHoverT: number | null = null;
                  if (hoverInfo) {
                    const tAt =
                      axisMode === "reset_align" && hoverInfo.relSecLeft !== undefined
                        ? lane.domain.to - hoverInfo.relSecLeft
                        : hoverInfo.t;
                    if (tAt >= lane.domain.from && tAt <= lane.domain.to) {
                      laneHoverX = lane.toX(tAt);
                      laneHoverT = tAt;
                    }
                  }

                  // Sub-axis ticks when in split reset-cycle mode
                  const laneTickCount = Math.max(4, Math.min(7, Math.floor(plotW / 130)));
                  const laneTicks =
                    axisMode === "reset_split"
                      ? Array.from({ length: laneTickCount + 1 }, (_, i) => {
                          const f = i / laneTickCount;
                          const tv = lane.domain.from + lane.span * f;
                          return { x: padL + f * plotW, label: fmtTimeShort(tv, lane.span / 3600) };
                        })
                      : sharedTicks.map((tk) => ({ x: padL + tk.frac * plotW, label: tk.label }));

                  // Fit model swatches cleanly inside available header width
                  const maxSwatches = Math.max(2, Math.min(5, Math.floor((plotW - 260) / 86)));
                  const swatches = lane.bk.families.slice(0, maxSwatches);

                  return (
                    <g key={lane.id}>
                      {/* Lane Header Strip */}
                      <rect
                        x={padL}
                        y={lane.y0}
                        width={plotW}
                        height={lane.headerH}
                        fill="#141820"
                      />
                      {/* Pure Plot Background */}
                      <rect
                        x={padL}
                        y={lane.plotY0}
                        width={plotW}
                        height={lane.plotH}
                        fill="#0F1218"
                      />
                      <line
                        x1={padL}
                        x2={padL + plotW}
                        y1={lane.plotY0}
                        y2={lane.plotY0}
                        stroke="rgba(255,255,255,0.08)"
                        strokeWidth={1}
                      />
                      <line
                        x1={padL}
                        x2={padL + plotW}
                        y1={lane.plotY1}
                        y2={lane.plotY1}
                        stroke="rgba(255,255,255,0.08)"
                        strokeWidth={1}
                      />

                      {/* Lane Title + Cycle Span / Calls */}
                      <circle cx={padL + 10} cy={lane.y0 + 11} r={3.2} fill={lane.color} />
                      <text
                        x={padL + 19}
                        y={lane.y0 + 14.5}
                        fontSize={11}
                        fontWeight={700}
                        fill="#EDF0F5"
                      >
                        {lane.meta.name}
                      </text>
                      <text
                        x={padL + 19 + Math.min(130, lane.meta.name.length * 11 + 12)}
                        y={lane.y0 + 14.5}
                        fontSize={10}
                        fill="#7D8799"
                        className="font-mono tabular-nums"
                      >
                        {lane.tag}
                        {axisMode !== "unified"
                          ? ` · ${fmtSpanCompact(lane.domain.from, lane.domain.to)}`
                          : ""}
                        {lane.bk.totalCalls > 0 ? ` · ${lane.bk.totalCalls}${t.callsUnit}` : ""}
                      </text>

                      {/* Right-Aligned Dynamic Model-Family Swatches */}
                      {swatches.length > 0 && (
                        <g
                          transform={`translate(${
                            padL + plotW - swatches.length * 86 - 4
                          }, ${lane.y0 + 6})`}
                        >
                          {swatches.map((fam, idx) => (
                            <g key={fam} transform={`translate(${idx * 86}, 0)`}>
                              <rect
                                x={0}
                                y={1}
                                width={8}
                                height={8}
                                rx={1.5}
                                fill={getFamilyColor(fam)}
                                opacity={0.88}
                              />
                              <text
                                x={11}
                                y={8.5}
                                fontSize={9.5}
                                fontWeight={600}
                                fill="#9AA3B2"
                              >
                                {fam}
                              </text>
                            </g>
                          ))}
                        </g>
                      )}

                      {/* Future Shaded Region (strictly inside [plotY0..plotY1]) */}
                      {hasFuture && (
                        <rect
                          x={futureShadeX}
                          y={lane.plotY0}
                          width={Math.max(0, padL + plotW - futureShadeX)}
                          height={lane.plotH}
                          fill="rgba(255,255,255,0.025)"
                        />
                      )}

                      {/* 100% Full-Height Fine-Grained Model-Family Buckets */}
                      {lane.bk.buckets.map((bk) => {
                        const x0 = Math.max(padL, lane.toX(bk.t0));
                        const x1 = Math.min(padL + plotW, lane.toX(bk.t1));
                        const rawW = x1 - x0;
                        if (rawW <= 0.15) return null;
                        const bw = rawW > 2.4 ? rawW - 0.6 : Math.max(0.8, rawW);
                        const activeFams = lane.bk.families.filter(
                          (f) => (bk.callsByFam[f] || 0) > 0
                        );
                        const totalWeight = activeFams.reduce(
                          (acc, f) => acc + (bk.callsByFam[f] || 0),
                          0
                        );
                        if (totalWeight <= 0) return null;
                        let curBottom = lane.plotY1;
                        return (
                          <g key={`${lane.id}-bk-${bk.t0}`}>
                            {activeFams.map((fam, fIdx) => {
                              const w = bk.callsByFam[fam] || 0;
                              const isLast = fIdx === activeFams.length - 1;
                              const nextTop = isLast
                                ? lane.plotY0
                                : curBottom - (w / totalWeight) * lane.plotH;
                              const bh = Math.max(0.5, curBottom - nextTop);
                              const rectY = nextTop;
                              curBottom = nextTop;
                              return (
                                <rect
                                  key={fam}
                                  x={x0}
                                  y={rectY}
                                  width={bw}
                                  height={bh}
                                  fill={getFamilyColor(fam)}
                                  opacity={0.30}
                                />
                              );
                            })}
                          </g>
                        );
                      })}

                      {/* Horizontal Grid & Y Labels */}
                      {yTicks.map((val, yIdx) => {
                        const y = toY(val);
                        return (
                          <g key={`${lane.id}-y-${yIdx}`}>
                            <line
                              x1={padL}
                              x2={padL + plotW}
                              y1={y}
                              y2={y}
                              stroke="rgba(255,255,255,0.05)"
                              strokeWidth={1}
                            />
                            <text
                              x={padL - 7}
                              y={y + 3.5}
                              textAnchor="end"
                              fill="#788296"
                              fontSize={10}
                              className="tabular-nums font-mono"
                            >
                              {val.toFixed(0)}%
                            </text>
                          </g>
                        );
                      })}

                      {/* Vertical Gridlines & Per-Lane Sub-Axis Labels (in reset_split mode) */}
                      {laneTicks.map((tk, xIdx) => (
                        <g key={`${lane.id}-x-${xIdx}`}>
                          <line
                            x1={tk.x}
                            x2={tk.x}
                            y1={lane.plotY0}
                            y2={lane.plotY1}
                            stroke="rgba(255,255,255,0.04)"
                            strokeWidth={1}
                            strokeDasharray="2 3"
                          />
                          {axisMode === "reset_split" && (
                            <text
                              x={tk.x}
                              y={lane.plotY1 + 12}
                              textAnchor={
                                xIdx === 0
                                  ? "start"
                                  : xIdx === laneTicks.length - 1
                                    ? "end"
                                    : "middle"
                              }
                              fill="#788296"
                              fontSize={9.5}
                              className="tabular-nums font-mono"
                            >
                              {tk.label}
                            </text>
                          )}
                        </g>
                      ))}

                      {/* Dashed Reference Lines & Future Forecast */}
                      {stepPath && (
                        <path
                          d={stepPath}
                          fill="none"
                          stroke="#7FC3EC"
                          strokeOpacity={0.42}
                          strokeWidth={1.15}
                          strokeDasharray="3.5 2.5"
                        />
                      )}
                      {sub5hPath && (
                        <path
                          d={sub5hPath}
                          fill="none"
                          stroke="#7CE5BA"
                          strokeOpacity={0.55}
                          strokeWidth={1.25}
                          strokeDasharray="3.5 2.5"
                        />
                      )}
                      {forecastD && (
                        <path
                          d={forecastD}
                          fill="none"
                          stroke={lane.color}
                          strokeOpacity={0.55}
                          strokeWidth={1.5}
                          strokeDasharray="5 3.5"
                        />
                      )}

                      {/* Smooth Concurrency-Colored Curve */}
                      {coloredRuns.map((run, rIdx) => (
                        <path
                          key={`${lane.id}-run-${rIdx}`}
                          d={run.pts
                            .map(
                              (p, pIdx) =>
                                `${pIdx === 0 ? "M" : "L"}${lane.toX(p.t).toFixed(1)},${toY(
                                  p.v
                                ).toFixed(1)}`
                            )
                            .join(" ")}
                          fill="none"
                          stroke={run.color}
                          strokeWidth={2.2}
                          strokeLinecap="round"
                          strokeLinejoin="round"
                        />
                      ))}

                      {/* Strictly Clipped Vertical "NOW" Line (ONLY inside [plotY0..plotY1], never touches header!) */}
                      {nowInLane && hasFuture && (
                        <g pointerEvents="none">
                          <line
                            x1={xNow}
                            x2={xNow}
                            y1={lane.plotY0}
                            y2={lane.plotY1}
                            stroke="#EA580C"
                            strokeWidth={1.35}
                            strokeOpacity={0.85}
                          />
                          <rect
                            x={Math.max(padL + 2, Math.min(padL + plotW - 32, xNow - 15))}
                            y={lane.plotY0 + 3}
                            width={30}
                            height={14}
                            rx={2.5}
                            fill="#EA580C"
                          />
                          <text
                            x={Math.max(padL + 17, Math.min(padL + plotW - 17, xNow))}
                            y={lane.plotY0 + 13}
                            textAnchor="middle"
                            fontSize={9}
                            fontWeight={700}
                            fill="#FFFFFF"
                          >
                            {isEn ? "NOW" : "现在"}
                          </text>
                        </g>
                      )}

                      {/* Strictly Clipped Drag-to-Zoom Band (ONLY inside active lane plot!) */}
                      {dragState &&
                        dragState.laneIdx === laneIdx &&
                        Math.abs(dragState.curX - dragState.startX) >= 4 && (
                          <rect
                            x={Math.min(dragState.startX, dragState.curX)}
                            y={lane.plotY0}
                            width={Math.abs(dragState.curX - dragState.startX)}
                            height={lane.plotH}
                            fill="rgba(230, 184, 76, 0.15)"
                            stroke="#E6B84C"
                            strokeWidth={1}
                            strokeDasharray="3 2"
                            pointerEvents="none"
                          />
                        )}

                      {/* Strictly Clipped Hover Crosshair (ONLY inside [plotY0..plotY1], NEVER crosses headers!) */}
                      {laneHoverX !== null && laneHoverT !== null && (
                        <g pointerEvents="none">
                          <line
                            x1={laneHoverX}
                            x2={laneHoverX}
                            y1={lane.plotY0}
                            y2={lane.plotY1}
                            stroke="rgba(230,184,76,0.58)"
                            strokeWidth={1.1}
                            strokeDasharray="3 3"
                          />
                          {laneHoverT <= nowUnix + 30 &&
                            lane.pts.length > 0 &&
                            (() => {
                              const hv = nearestVal(lane.pts, laneHoverT);
                              if (hv === null) return null;
                              return (
                                <circle
                                  cx={laneHoverX}
                                  cy={toY(hv)}
                                  r={3.8}
                                  fill={lane.color}
                                  stroke="#0E1014"
                                  strokeWidth={1.5}
                                />
                              );
                            })()}
                        </g>
                      )}
                    </g>
                  );
                })}
              </>
            ) : (
              /* Overlay Mode */
              (() => {
                const plotY0 = padT + 6;
                const plotY1 = H - 24;
                const plotH = Math.max(40, plotY1 - plotY0);
                const baseLane = lanes[0];
                const toY = (v: number) =>
                  plotY0 +
                  (1 -
                    (Math.max(overlayDomain.minY, Math.min(overlayDomain.maxY, v)) -
                      overlayDomain.minY) /
                      Math.max(0.5, overlayDomain.maxY - overlayDomain.minY)) *
                    plotH;
                const yTicks = [0, 0.25, 0.5, 0.75, 1].map(
                  (f) => overlayDomain.minY + (overlayDomain.maxY - overlayDomain.minY) * f
                );
                const ovHoverX =
                  hoverInfo && hoverInfo.t >= baseLane.domain.from && hoverInfo.t <= baseLane.domain.to
                    ? baseLane.toX(hoverInfo.t)
                    : null;
                return (
                  <g>
                    {yTicks.map((val, i) => {
                      const y = toY(val);
                      return (
                        <g key={i}>
                          <line
                            x1={padL}
                            x2={padL + plotW}
                            y1={y}
                            y2={y}
                            stroke="rgba(255,255,255,0.055)"
                            strokeWidth={1}
                          />
                          <text
                            x={padL - 8}
                            y={y + 3.5}
                            textAnchor="end"
                            fill="#788296"
                            fontSize={10.5}
                            className="tabular-nums font-mono"
                          >
                            {val.toFixed(0)}%
                          </text>
                        </g>
                      );
                    })}
                    {sharedTicks.map((tk, i) => (
                      <line
                        key={i}
                        x1={padL + tk.frac * plotW}
                        x2={padL + tk.frac * plotW}
                        y1={plotY0}
                        y2={plotY1}
                        stroke="rgba(255,255,255,0.035)"
                        strokeWidth={1}
                      />
                    ))}
                    <path
                      d={buildStaircasePath(codexStepPts, lanes[0].toX, toY)}
                      fill="none"
                      stroke="#7FC3EC"
                      strokeOpacity={0.42}
                      strokeWidth={1.2}
                      strokeDasharray="4 3"
                    />
                    {show5h && (
                      <path
                        d={buildContinuousPath(gemini5hPts, lanes[1].toX, toY)}
                        fill="none"
                        stroke="#7CE5BA"
                        strokeOpacity={0.55}
                        strokeWidth={1.3}
                        strokeDasharray="4 3"
                      />
                    )}
                    {lanes[2] && (
                      <path
                        d={buildContinuousPath(claudePts, lanes[2].toX, toY)}
                        fill="none"
                        stroke="#E58E52"
                        strokeWidth={2.1}
                        strokeLinejoin="round"
                        strokeLinecap="round"
                      />
                    )}
                    <path
                      d={buildContinuousPath(geminiPts, lanes[1].toX, toY)}
                      fill="none"
                      stroke="#3DD598"
                      strokeWidth={2.1}
                      strokeLinejoin="round"
                      strokeLinecap="round"
                    />
                    <path
                      d={buildContinuousPath(codexPts, lanes[0].toX, toY)}
                      fill="none"
                      stroke="#4EA8DE"
                      strokeWidth={2.2}
                      strokeLinejoin="round"
                      strokeLinecap="round"
                    />
                    {ovHoverX !== null && (
                      <line
                        x1={ovHoverX}
                        x2={ovHoverX}
                        y1={plotY0}
                        y2={plotY1}
                        stroke="rgba(230,184,76,0.55)"
                        strokeWidth={1.1}
                        strokeDasharray="3 3"
                        pointerEvents="none"
                      />
                    )}
                  </g>
                );
              })()
            )}

            {/* Shared Bottom X-Axis Labels (for unified / reset_align / overlay modes) */}
            {(axisMode !== "reset_split" || viewMode === "overlay") &&
              sharedTicks.map((tk, idx) => (
                <text
                  key={`xt-${idx}`}
                  x={padL + tk.frac * plotW}
                  y={H - 6}
                  textAnchor={
                    idx === 0 ? "start" : idx === sharedTicks.length - 1 ? "end" : "middle"
                  }
                  fill="#788296"
                  fontSize={10}
                  className="tabular-nums font-mono"
                >
                  {tk.label}
                </text>
              ))}
          </svg>
        )}

        {/* Rich Hover Tooltip */}
        {tooltipData && (
          <div
            className="pointer-events-none absolute top-2 z-20 rounded-[6px] bg-[#121723]/95 border border-white/[0.14] px-2.5 py-2 text-[11px] tabular-nums shadow-lg space-y-1 min-w-[205px]"
            style={{
              left:
                tooltipData.anchorX > W * 0.62
                  ? undefined
                  : `${Math.min(W - 220, tooltipData.anchorX + 14)}px`,
              right:
                tooltipData.anchorX > W * 0.62
                  ? `${Math.min(W - 220, W - tooltipData.anchorX + 14)}px`
                  : undefined,
            }}
          >
            <div className="text-[10.5px] font-semibold font-mono text-[#9BA6BD] border-b border-white/[0.08] pb-1">
              {axisMode === "reset_align" && tooltipData.relSecLeft !== undefined
                ? `${isEn ? "To reset" : "距重置"} ${fmtRemainingCountdown(tooltipData.relSecLeft)}`
                : fmtTimeFull(tooltipData.primaryT)}
            </div>
            {tooltipData.items.map(({ lane, val, isFuture }) =>
              val !== null ? (
                <div key={lane.id} className="flex items-center justify-between gap-3">
                  <span style={{ color: lane.color }} className="truncate max-w-[100px]">
                    {lane.meta.name}
                  </span>
                  <span className="font-bold font-mono text-white">
                    {isFuture ? `≈${val.toFixed(1)}%` : `${val.toFixed(2)}%`}
                  </span>
                </div>
              ) : null
            )}
            {tooltipData.items.some((x) => x.bk !== null) && (
              <div className="pt-1 border-t border-white/[0.08] space-y-0.5 text-[10px] font-mono text-[#A8B4C8]">
                {tooltipData.items
                  .filter((x) => x.bk !== null)
                  .map(({ lane, bk }) => {
                    const topFams = Object.entries(bk!.callsByFam)
                      .sort((a, b) => b[1] - a[1])
                      .slice(0, 2)
                      .map(([f, n]) => `${f}×${n}`)
                      .join(" ");
                    return (
                      <div key={lane.id} className="flex items-center justify-between gap-2">
                        <span style={{ color: lane.color }}>
                          {lane.tag} {fmtBucketLabel(bucketSec)}
                        </span>
                        <span className="text-[#DCE3F0] truncate">
                          {topFams} · {bk!.concurrency.toFixed(1)}x
                        </span>
                      </div>
                    );
                  })}
              </div>
            )}
          </div>
        )}
      </div>
    </div>
  );
};
