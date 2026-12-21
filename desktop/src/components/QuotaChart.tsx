import React, { useMemo, useRef, useState } from "react";
import type { AppLang, BucketDebitEvent, HistorySeriesPoint } from "../types";
import { useI18n } from "../i18n";

interface QuotaChartProps {
  series: HistorySeriesPoint[];
  bucketEvents?: BucketDebitEvent[];
  rangeFrom: number;
  rangeTo: number;
  onZoomRange?: (fromUnix: number, toUnix: number) => void;
  poolNames?: { codex: string; gemini: string; claude: string };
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
  "G4-Neon": "#10B981",
  "G4-Carbon": "#A855F7",
  "G4-Hydrogen": "#14B8A6",
  "Orchestrator": "#F59E0B",
  "Flash": "#34D399",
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
  if (m.includes("flash")) return "Flash";
  if (m.includes("opus")) return "Opus";
  if (m.includes("sonnet")) return "Sonnet";
  if (m.includes("haiku")) return "Haiku";
  const cleaned = (model || "Other")
    .replace(/^gemini-/, "G-")
    .replace(/^gpt-/, "")
    .replace(/-(high|medium|low|xhigh|preview|latest)$/i, "");
  return cleaned.length > 12 ? cleaned.slice(0, 12) : cleaned || "Other";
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

function fmtTimeFull(unixSec: number): string {
  const d = new Date(unixSec * 1000);
  const mm = String(d.getMonth() + 1).padStart(2, "0");
  const dd = String(d.getDate()).padStart(2, "0");
  const hh = String(d.getHours()).padStart(2, "0");
  const mi = String(d.getMinutes()).padStart(2, "0");
  const ss = String(d.getSeconds()).padStart(2, "0");
  return `${mm}-${dd} ${hh}:${mi}:${ss}`;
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
 * Reconcile speculative pre-poll downward dips (sawtooth hair) inside each reset cycle:
 * Within a single quota cycle (no real reset jump > 5% and no offline gap > 75m),
 * remaining quota cannot regenerate upward; any temporary dip below a subsequent
 * authoritative server reading is flattened to that true floor.
 */
function reconcileNoHair(
  rawPts: Array<{ t: number; v: number }>
): Array<{ t: number; v: number }> {
  if (rawPts.length < 2) return rawPts;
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
    const fixed = cyc.map((p) => ({ ...p }));
    let floorV = fixed[fixed.length - 1].v;
    for (let i = fixed.length - 2; i >= 0; i--) {
      if (fixed[i].v < floorV) {
        fixed[i].v = floorV;
      } else {
        floorV = fixed[i].v;
      }
    }
    // Collapse redundant collinear points with identical value (>2 in a row) to keep SVG razor crisp
    for (let i = 0; i < fixed.length; i++) {
      const p = fixed[i];
      if (
        out.length >= 2 &&
        i > 0 &&
        i < fixed.length - 1 &&
        Math.abs(out[out.length - 1].v - p.v) < 0.001 &&
        Math.abs(fixed[i + 1].v - p.v) < 0.001 &&
        p.t - out[out.length - 1].t < 1800
      ) {
        continue;
      }
      out.push(p);
    }
  }
  return out;
}

function sliceSeriesForWindow(
  series: HistorySeriesPoint[],
  getter: (p: HistorySeriesPoint) => number | null | undefined,
  fromU: number,
  toU: number,
  reconcile: boolean
): Array<{ t: number; v: number }> {
  const all: Array<{ t: number; v: number }> = [];
  for (const p of series) {
    const v = getter(p);
    if (typeof v === "number" && Number.isFinite(v)) {
      all.push({ t: p.t, v });
    }
  }
  const clean = reconcile ? reconcileNoHair(all) : all;
  let prior: { t: number; v: number } | null = null;
  const out: Array<{ t: number; v: number }> = [];
  for (const p of clean) {
    if (p.t < fromU) {
      prior = p;
    } else if (p.t <= toU) {
      out.push(p);
    }
  }
  if (prior && fromU - prior.t <= 24 * 3600) {
    out.unshift({ t: fromU, v: prior.v });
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
    return { minY: Math.max(0, Math.floor(lo - pad)), maxY: Math.min(100, Math.ceil(hi + pad)) };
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

export const QuotaChart: React.FC<QuotaChartProps> = ({
  series,
  bucketEvents = [],
  rangeFrom,
  rangeTo,
  onZoomRange,
  poolNames,
  lang = "zh",
}) => {
  const { t } = useI18n(lang);
  const isEn = lang === "en";
  const [viewMode, setViewMode] = useState<ViewMode>("buckets");
  const [density, setDensity] = useState<BucketDensity>("fine");
  const [autoZoom, setAutoZoom] = useState<boolean>(true);
  const [show5h, setShow5h] = useState<boolean>(false);
  const [hoverT, setHoverT] = useState<number | null>(null);
  const [dragPx, setDragPx] = useState<{ start: number; cur: number } | null>(null);
  const dragStartRef = useRef<number | null>(null);

  const codexLabel = poolNames?.codex || "OpenAI Pro";
  const geminiLabel = poolNames?.gemini || "Google Ultra";
  const claudeLabel = poolNames?.claude || "Claude";

  const minT = Math.min(rangeFrom, rangeTo - 300);
  const maxT = Math.max(rangeTo, minT + 300);
  const spanSec = Math.max(300, maxT - minT);
  const spanHours = spanSec / 3600;
  const bucketSec = useMemo(() => chooseBucketSec(spanSec, density), [spanSec, density]);

  const codexPts = useMemo(
    () => sliceSeriesForWindow(series, (p) => p.codexSmoothPct, minT, maxT, false),
    [series, minT, maxT]
  );
  const codexStepPts = useMemo(
    () => sliceSeriesForWindow(series, (p) => p.codexServerPct, minT, maxT, false),
    [series, minT, maxT]
  );
  const geminiPts = useMemo(
    () => sliceSeriesForWindow(series, (p) => p.geminiWeeklyPct, minT, maxT, true),
    [series, minT, maxT]
  );
  const gemini5hPts = useMemo(
    () => sliceSeriesForWindow(series, (p) => p.gemini5hPct, minT, maxT, false),
    [series, minT, maxT]
  );
  const claudePts = useMemo(
    () => sliceSeriesForWindow(series, (p) => p.claudeWeeklyPct, minT, maxT, true),
    [series, minT, maxT]
  );

  const codexBk = useMemo(
    () => aggregatePoolBuckets(bucketEvents, "codex", minT, maxT, bucketSec),
    [bucketEvents, minT, maxT, bucketSec]
  );
  const geminiBk = useMemo(
    () => aggregatePoolBuckets(bucketEvents, "gemini", minT, maxT, bucketSec),
    [bucketEvents, minT, maxT, bucketSec]
  );
  const claudeBk = useMemo(
    () => aggregatePoolBuckets(bucketEvents, "claude", minT, maxT, bucketSec),
    [bucketEvents, minT, maxT, bucketSec]
  );

  const sharedMaxConc = Math.max(1.0, codexBk.maxConc, geminiBk.maxConc, claudeBk.maxConc);
  const hasClaude = claudePts.length > 0 || claudeBk.buckets.length > 0;

  const W = 960;
  const H = viewMode === "buckets" ? (hasClaude ? 344 : 276) : 252;
  const padL = 44;
  const padR = 14;
  const padT = 8;
  const padB = 24;
  const plotW = W - padL - padR;

  const toX = (u: number) => padL + ((u - minT) / spanSec) * plotW;
  const toT = (x: number) => minT + ((x - padL) / plotW) * spanSec;

  const xTicks = useMemo(() => {
    const count = 6;
    const arr: number[] = [];
    for (let i = 0; i <= count; i++) {
      arr.push(minT + (spanSec * i) / count);
    }
    return arr;
  }, [minT, spanSec]);

  const handlePointerDown = (e: React.PointerEvent<SVGSVGElement>) => {
    if (e.button !== 0 || !onZoomRange) return;
    const rect = e.currentTarget.getBoundingClientRect();
    const relX = ((e.clientX - rect.left) / Math.max(1, rect.width)) * W;
    if (relX >= padL && relX <= W - padR) {
      e.currentTarget.setPointerCapture(e.pointerId);
      dragStartRef.current = relX;
      setDragPx({ start: relX, cur: relX });
    }
  };

  const handlePointerMove = (e: React.PointerEvent<SVGSVGElement>) => {
    const rect = e.currentTarget.getBoundingClientRect();
    const relX = ((e.clientX - rect.left) / Math.max(1, rect.width)) * W;
    const clampedX = Math.max(padL, Math.min(W - padR, relX));
    if (dragStartRef.current !== null) {
      setDragPx({ start: dragStartRef.current, cur: clampedX });
    }
    if (relX >= padL && relX <= W - padR) {
      setHoverT(toT(clampedX));
    } else if (dragStartRef.current === null) {
      setHoverT(null);
    }
  };

  const handlePointerUp = (e: React.PointerEvent<SVGSVGElement>) => {
    if (dragStartRef.current !== null) {
      const rect = e.currentTarget.getBoundingClientRect();
      const relX = Math.max(
        padL,
        Math.min(W - padR, ((e.clientX - rect.left) / Math.max(1, rect.width)) * W)
      );
      const a = Math.min(dragStartRef.current, relX);
      const b = Math.max(dragStartRef.current, relX);
      dragStartRef.current = null;
      setDragPx(null);
      if (b - a >= 14 && onZoomRange) {
        const nextFrom = Math.round(toT(a));
        const nextTo = Math.round(toT(b));
        if (nextTo - nextFrom >= 300) {
          onZoomRange(nextFrom, nextTo);
        }
      }
    }
  };

  const hoverX = hoverT !== null ? toX(hoverT) : null;
  const hoverData = useMemo(() => {
    if (hoverT === null) return null;
    const cVal = nearestVal(codexPts, hoverT);
    const cSrv = nearestVal(codexStepPts, hoverT);
    const gVal = nearestVal(geminiPts, hoverT);
    const g5Val = nearestVal(gemini5hPts, hoverT);
    const clVal = nearestVal(claudePts, hoverT);
    const cBk = codexBk.buckets.find((b) => hoverT >= b.t0 && hoverT < b.t1) || null;
    const gBk = geminiBk.buckets.find((b) => hoverT >= b.t0 && hoverT < b.t1) || null;
    const clBk = claudeBk.buckets.find((b) => hoverT >= b.t0 && hoverT < b.t1) || null;
    return { t: hoverT, cVal, cSrv, gVal, g5Val, clVal, cBk, gBk, clBk };
  }, [hoverT, codexPts, codexStepPts, geminiPts, gemini5hPts, claudePts, codexBk, geminiBk, claudeBk]);

  // Stacked lanes configuration
  const lanes = useMemo(() => {
    const innerH = H - padT - padB;
    const gap = 6;
    if (!hasClaude) {
      const each = (innerH - gap) / 2;
      return [
        {
          id: "codex" as const,
          label: codexLabel,
          tag: "GPT",
          color: "#4EA8DE",
          pts: codexPts,
          stepPts: codexStepPts,
          sub5hPts: [] as Array<{ t: number; v: number }>,
          bk: codexBk,
          y0: padT,
          h: each,
        },
        {
          id: "gemini" as const,
          label: geminiLabel,
          tag: "GEM",
          color: "#3DD598",
          pts: geminiPts,
          stepPts: [] as Array<{ t: number; v: number }>,
          sub5hPts: gemini5hPts,
          bk: geminiBk,
          y0: padT + each + gap,
          h: each,
        },
      ];
    }
    const claudeActive = claudeBk.buckets.length > 0;
    const hCodex = Math.round((innerH - gap * 2) * (claudeActive ? 0.36 : 0.40));
    const hGemini = Math.round((innerH - gap * 2) * (claudeActive ? 0.36 : 0.40));
    const hClaude = innerH - gap * 2 - hCodex - hGemini;
    return [
      {
        id: "codex" as const,
        label: codexLabel,
        tag: "GPT",
        color: "#4EA8DE",
        pts: codexPts,
        stepPts: codexStepPts,
        sub5hPts: [] as Array<{ t: number; v: number }>,
        bk: codexBk,
        y0: padT,
        h: hCodex,
      },
      {
        id: "gemini" as const,
        label: geminiLabel,
        tag: "GEM",
        color: "#3DD598",
        pts: geminiPts,
        stepPts: [] as Array<{ t: number; v: number }>,
        sub5hPts: gemini5hPts,
        bk: geminiBk,
        y0: padT + hCodex + gap,
        h: hGemini,
      },
      {
        id: "claude" as const,
        label: claudeLabel,
        tag: "CLD",
        color: "#E58E52",
        pts: claudePts,
        stepPts: [] as Array<{ t: number; v: number }>,
        sub5hPts: [] as Array<{ t: number; v: number }>,
        bk: claudeBk,
        y0: padT + hCodex + hGemini + gap * 2,
        h: hClaude,
      },
    ];
  }, [
    H,
    hasClaude,
    codexLabel,
    geminiLabel,
    claudeLabel,
    codexPts,
    codexStepPts,
    geminiPts,
    gemini5hPts,
    claudePts,
    codexBk,
    geminiBk,
    claudeBk,
  ]);

  // Overlay domain (when in overlay mode)
  const overlayDomain = useMemo(() => {
    const all = [...codexPts, ...geminiPts, ...claudePts];
    return computeYDomain(all, autoZoom);
  }, [codexPts, geminiPts, claudePts, autoZoom]);

  const noData = codexPts.length < 2 && geminiPts.length < 2 && claudePts.length < 2;

  return (
    <div className="flex flex-col gap-2">
      {/* Compact Top Control Bar */}
      <div className="flex items-center justify-between gap-2 flex-wrap">
        <div className="flex items-center gap-1.5 flex-wrap">
          {/* View Mode Switch */}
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

          {/* Bucket Granularity Switch (Finer buckets!) */}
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

          {/* Optional Gemini 5h Dashed Toggle */}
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

      {/* Main SVG Plot */}
      <div className="relative w-full" style={{ height: H }}>
        {noData ? (
          <div className="w-full h-full flex items-center justify-center text-[12px] text-[#7E889E] bg-[#0E1014] rounded-[4px] border border-white/[0.05]">
            {t.noChartData}
          </div>
        ) : (
          <svg
            viewBox={`0 0 ${W} ${H}`}
            className="w-full h-full block select-none cursor-crosshair"
            preserveAspectRatio="none"
            style={{ touchAction: "none" }}
            onPointerDown={handlePointerDown}
            onPointerMove={handlePointerMove}
            onPointerUp={handlePointerUp}
            onPointerLeave={() => {
              if (dragStartRef.current === null) setHoverT(null);
            }}
          >
            <rect x={0} y={0} width={W} height={H} fill="#0E1014" rx={4} />

            {viewMode === "buckets" ? (
              <>
                {lanes.map((lane) => {
                  const headerH = 20;
                  const plotY0 = lane.y0 + headerH;
                  const plotY1 = lane.y0 + lane.h;
                  const plotH = Math.max(24, plotY1 - plotY0);
                  const dom = computeYDomain(lane.pts, autoZoom);
                  const toY = (v: number) =>
                    plotY0 +
                    (1 -
                      (Math.max(dom.minY, Math.min(dom.maxY, v)) - dom.minY) /
                        Math.max(0.5, dom.maxY - dom.minY)) *
                      plotH;
                  const yTicks = [dom.minY, (dom.minY + dom.maxY) / 2, dom.maxY];
                  const coloredRuns = buildColoredSegments(
                    lane.pts,
                    lane.bk.buckets,
                    sharedMaxConc,
                    lane.color
                  );
                  const stepPath =
                    lane.stepPts.length >= 2
                      ? buildStaircasePath(lane.stepPts, toX, toY)
                      : "";
                  const sub5hPath =
                    show5h && lane.sub5hPts.length >= 2
                      ? buildContinuousPath(lane.sub5hPts, toX, toY)
                      : "";
                  const swatches = lane.bk.families.slice(0, 5);

                  return (
                    <g key={lane.id}>
                      {/* Lane Background & Header Strip */}
                      <rect
                        x={padL}
                        y={lane.y0}
                        width={plotW}
                        height={headerH}
                        fill="#141820"
                      />
                      <rect
                        x={padL}
                        y={plotY0}
                        width={plotW}
                        height={plotH}
                        fill="#0F1218"
                      />
                      <line
                        x1={padL}
                        x2={padL + plotW}
                        y1={plotY0}
                        y2={plotY0}
                        stroke="rgba(255,255,255,0.08)"
                        strokeWidth={0.8}
                      />
                      <line
                        x1={padL}
                        x2={padL + plotW}
                        y1={plotY1}
                        y2={plotY1}
                        stroke="rgba(255,255,255,0.07)"
                        strokeWidth={0.8}
                      />

                      {/* Lane Title + Call Count */}
                      <circle cx={padL + 9} cy={lane.y0 + 10} r={3} fill={lane.color} />
                      <text
                        x={padL + 17}
                        y={lane.y0 + 13.5}
                        fontSize={10.5}
                        fontWeight={700}
                        fill="#EDF0F5"
                      >
                        {lane.label}
                      </text>
                      <text
                        x={padL + 17 + Math.min(120, lane.label.length * 10 + 14)}
                        y={lane.y0 + 13.5}
                        fontSize={9.5}
                        fill="#7D8799"
                        className="font-mono tabular-nums"
                      >
                        {lane.tag}
                        {lane.bk.totalCalls > 0
                          ? ` · ${lane.bk.totalCalls}${t.callsUnit}`
                          : ""}
                      </text>

                      {/* Right-Aligned Dynamic Model-Family Swatches */}
                      <g
                        transform={`translate(${
                          padL + plotW - swatches.length * 76 - 4
                        }, ${lane.y0 + 5})`}
                      >
                        {swatches.map((fam, idx) => (
                          <g key={fam} transform={`translate(${idx * 76}, 0)`}>
                            <rect
                              x={0}
                              y={1}
                              width={8}
                              height={8}
                              rx={1.5}
                              fill={getFamilyColor(fam)}
                              opacity={0.85}
                            />
                            <text
                              x={11}
                              y={8.5}
                              fontSize={9.2}
                              fontWeight={600}
                              fill="#9AA3B2"
                            >
                              {fam}
                            </text>
                          </g>
                        ))}
                      </g>

                      {/* 100% Full-Height Fine-Grained Model-Family Buckets */}
                      {lane.bk.buckets.map((bk) => {
                        const x0 = Math.max(padL, toX(bk.t0));
                        const x1 = Math.min(padL + plotW, toX(bk.t1));
                        const rawW = x1 - x0;
                        if (rawW <= 0.15) return null;
                        // Subtle 0.6px hairline separation on wider buckets for crisp micro-bar read
                        const bw = rawW > 2.4 ? rawW - 0.6 : Math.max(0.8, rawW);
                        const activeFams = lane.bk.families.filter(
                          (f) => (bk.callsByFam[f] || 0) > 0
                        );
                        const totalWeight = activeFams.reduce(
                          (acc, f) => acc + (bk.callsByFam[f] || 0),
                          0
                        );
                        if (totalWeight <= 0) return null;
                        let curBottom = plotY1;
                        return (
                          <g key={`${lane.id}-bk-${bk.t0}`}>
                            {activeFams.map((fam, fIdx) => {
                              const w = bk.callsByFam[fam] || 0;
                              const isLast = fIdx === activeFams.length - 1;
                              const nextTop = isLast
                                ? plotY0
                                : curBottom - (w / totalWeight) * plotH;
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
                              strokeWidth={0.8}
                            />
                            <text
                              x={padL - 6}
                              y={y + 3}
                              textAnchor="end"
                              fill="#788296"
                              fontSize={9.5}
                              className="tabular-nums font-mono"
                            >
                              {val.toFixed(0)}%
                            </text>
                          </g>
                        );
                      })}

                      {/* Vertical Time Gridlines */}
                      {xTicks.map((tVal, xIdx) => {
                        const x = toX(tVal);
                        return (
                          <line
                            key={`${lane.id}-x-${xIdx}`}
                            x1={x}
                            x2={x}
                            y1={plotY0}
                            y2={plotY1}
                            stroke="rgba(255,255,255,0.04)"
                            strokeWidth={0.8}
                            strokeDasharray="2 3"
                          />
                        );
                      })}

                      {/* Dashed Reference Lines */}
                      {stepPath && (
                        <path
                          d={stepPath}
                          fill="none"
                          stroke="#7FC3EC"
                          strokeOpacity={0.42}
                          strokeWidth={1.1}
                          strokeDasharray="3.5 2.5"
                          vectorEffect="non-scaling-stroke"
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
                          vectorEffect="non-scaling-stroke"
                        />
                      )}

                      {/* Concurrency-Colored Reconciled Smooth Curve */}
                      {coloredRuns.map((run, rIdx) => (
                        <path
                          key={`${lane.id}-run-${rIdx}`}
                          d={run.pts
                            .map(
                              (p, pIdx) =>
                                `${pIdx === 0 ? "M" : "L"}${toX(p.t).toFixed(1)},${toY(p.v).toFixed(1)}`
                            )
                            .join(" ")}
                          fill="none"
                          stroke={run.color}
                          strokeWidth={2.15}
                          strokeLinecap="round"
                          strokeLinejoin="round"
                          vectorEffect="non-scaling-stroke"
                        />
                      ))}

                      {/* Hover Dot on Curve */}
                      {hoverX !== null && hoverT !== null && lane.pts.length > 0 && (() => {
                        const hv = nearestVal(lane.pts, hoverT);
                        if (hv === null) return null;
                        return (
                          <circle
                            cx={hoverX}
                            cy={toY(hv)}
                            r={3.5}
                            fill={lane.color}
                            stroke="#0E1014"
                            strokeWidth={1.4}
                          />
                        );
                      })()}
                    </g>
                  );
                })}
              </>
            ) : (
              /* Overlay Mode */
              (() => {
                const plotY0 = padT + 4;
                const plotY1 = H - padB;
                const plotH = Math.max(40, plotY1 - plotY0);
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
                    {xTicks.map((tVal, i) => (
                      <line
                        key={i}
                        x1={toX(tVal)}
                        x2={toX(tVal)}
                        y1={plotY0}
                        y2={plotY1}
                        stroke="rgba(255,255,255,0.035)"
                        strokeWidth={1}
                      />
                    ))}
                    <path
                      d={buildStaircasePath(codexStepPts, toX, toY)}
                      fill="none"
                      stroke="#7FC3EC"
                      strokeOpacity={0.42}
                      strokeWidth={1.2}
                      strokeDasharray="4 3"
                      vectorEffect="non-scaling-stroke"
                    />
                    {show5h && (
                      <path
                        d={buildContinuousPath(gemini5hPts, toX, toY)}
                        fill="none"
                        stroke="#7CE5BA"
                        strokeOpacity={0.55}
                        strokeWidth={1.3}
                        strokeDasharray="4 3"
                        vectorEffect="non-scaling-stroke"
                      />
                    )}
                    <path
                      d={buildContinuousPath(claudePts, toX, toY)}
                      fill="none"
                      stroke="#E58E52"
                      strokeWidth={2.1}
                      strokeLinejoin="round"
                      strokeLinecap="round"
                      vectorEffect="non-scaling-stroke"
                    />
                    <path
                      d={buildContinuousPath(geminiPts, toX, toY)}
                      fill="none"
                      stroke="#3DD598"
                      strokeWidth={2.1}
                      strokeLinejoin="round"
                      strokeLinecap="round"
                      vectorEffect="non-scaling-stroke"
                    />
                    <path
                      d={buildContinuousPath(codexPts, toX, toY)}
                      fill="none"
                      stroke="#4EA8DE"
                      strokeWidth={2.2}
                      strokeLinejoin="round"
                      strokeLinecap="round"
                      vectorEffect="non-scaling-stroke"
                    />
                  </g>
                );
              })()
            )}

            {/* Shared Bottom X-Axis Labels */}
            {xTicks.map((tVal, idx) => (
              <text
                key={`xt-${idx}`}
                x={toX(tVal)}
                y={H - 6}
                textAnchor={idx === 0 ? "start" : idx === xTicks.length - 1 ? "end" : "middle"}
                fill="#788296"
                fontSize={10}
                className="tabular-nums font-mono"
              >
                {fmtTimeShort(tVal, spanHours)}
              </text>
            ))}

            {/* Drag-to-Zoom Selection Band */}
            {dragPx && Math.abs(dragPx.cur - dragPx.start) >= 4 && (
              <rect
                x={Math.min(dragPx.start, dragPx.cur)}
                y={padT}
                width={Math.abs(dragPx.cur - dragPx.start)}
                height={H - padT - padB}
                fill="rgba(230, 184, 76, 0.14)"
                stroke="#E6B84C"
                strokeWidth={1}
                strokeDasharray="3 2"
                pointerEvents="none"
              />
            )}

            {/* Synchronized Vertical Hover Crosshair */}
            {hoverX !== null && (
              <line
                x1={hoverX}
                x2={hoverX}
                y1={padT}
                y2={H - padB}
                stroke="rgba(230,184,76,0.48)"
                strokeWidth={1}
                strokeDasharray="3 3"
                pointerEvents="none"
              />
            )}
          </svg>
        )}

        {/* Rich Hover Tooltip (Quota + Fine Bucket Breakdown) */}
        {hoverData && hoverX !== null && (
          <div
            className="pointer-events-none absolute top-2 z-20 rounded-[6px] bg-[#121723]/95 border border-white/[0.14] px-2.5 py-2 text-[11px] tabular-nums shadow-lg space-y-1 min-w-[186px]"
            style={{
              left: hoverX > W * 0.62 ? undefined : `calc(${(hoverX / W) * 100}% + 12px)`,
              right: hoverX > W * 0.62 ? `calc(${((W - hoverX) / W) * 100}% + 12px)` : undefined,
            }}
          >
            <div className="text-[10.5px] font-semibold font-mono text-[#9BA6BD] border-b border-white/[0.08] pb-1">
              {fmtTimeFull(hoverData.t)}
            </div>
            {hoverData.cVal !== null && (
              <div className="flex items-center justify-between gap-3">
                <span className="text-[#93C5FD] truncate max-w-[92px]">{codexLabel}</span>
                <span className="font-bold font-mono text-white">
                  {hoverData.cVal.toFixed(2)}%
                  {hoverData.cSrv !== null ? ` (${hoverData.cSrv.toFixed(0)}%)` : ""}
                </span>
              </div>
            )}
            {hoverData.gVal !== null && (
              <div className="flex items-center justify-between gap-3">
                <span className="text-emerald-300 truncate max-w-[92px]">{geminiLabel}</span>
                <span className="font-bold font-mono text-white">
                  {hoverData.gVal.toFixed(2)}%
                </span>
              </div>
            )}
            {hoverData.clVal !== null && (
              <div className="flex items-center justify-between gap-3">
                <span className="text-amber-300 truncate max-w-[92px]">{claudeLabel}</span>
                <span className="font-bold font-mono text-white">
                  {hoverData.clVal.toFixed(2)}%
                </span>
              </div>
            )}
            {(hoverData.cBk || hoverData.gBk || hoverData.clBk) && (
              <div className="pt-1 border-t border-white/[0.08] space-y-0.5 text-[10px] font-mono text-[#A8B4C8]">
                {[
                  { tag: "GPT", bk: hoverData.cBk, col: "#4EA8DE" },
                  { tag: "GEM", bk: hoverData.gBk, col: "#3DD598" },
                  { tag: "CLD", bk: hoverData.clBk, col: "#E58E52" },
                ]
                  .filter((x) => x.bk !== null)
                  .map(({ tag, bk, col }) => {
                    const topFams = Object.entries(bk!.callsByFam)
                      .sort((a, b) => b[1] - a[1])
                      .slice(0, 2)
                      .map(([f, n]) => `${f}×${n}`)
                      .join(" ");
                    return (
                      <div key={tag} className="flex items-center justify-between gap-2">
                        <span style={{ color: col }}>
                          {tag} {fmtBucketLabel(bucketSec)}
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
