import React, { useEffect, useMemo, useRef, useState } from "react";
import type { AppLang, BucketDebitEvent, HistorySeriesPoint } from "../types";
import { useI18n } from "../i18n";
import { createModelAliasResolver } from "../modelAliases";
import {
  buildCodexCreditsSeries,
  buildCodexStepPoints,
  buildContinuousCodexSeries,
  chronological,
  isCodexRollover,
  isCreditsSeriesBreak,
  isQuotaReset,
  isSeriesBreak,
  latestCodexAnchorTs,
  latestCodexCreditsTs,
  lowerBoundT,
  shouldAutoUseCreditsAxis,
  sortFinitePoints,
  toDeciseconds,
  upperBoundT,
} from "../chartSeries";
import {
  fmtCreditsAxis,
  fmtCreditsHero,
  fmtCreditsNumber,
  isCodexRemExhausted,
} from "../creditsFormat";

export type AxisMode = "reset_split" | "reset_align" | "unified";
export type ViewMode = "buckets" | "overlay";
export type BucketDensity = "ultra" | "fine" | "std";

export interface PoolMeta {
  name: string;
  remPct: number | null;
  serverRemInt?: number | null;
  lastAnchorTs?: number | null;
  stateRev?: number | null;
  ratePctPerH: number;
  resetUnix: number | null;
  credits?: number | null;
  creditsMode?: boolean;
  creditsRatePerH?: number;
}

interface QuotaChartProps {
  series: HistorySeriesPoint[];
  historyCodexStateRev?: number | null;
  historyCodexCreditsMode?: boolean | null;
  historyCodexCredits?: number | null;
  bucketEvents?: BucketDebitEvent[];
  axisMode: AxisMode;
  viewMode: ViewMode;
  density: BucketDensity;
  autoZoom: boolean;
  show5h: boolean;
  rangeFrom: number;
  rangeTo: number;
  nowUnix: number;
  onZoomRange?: (fromUnix: number, toUnix: number) => void;
  pools: { codex: PoolMeta; gemini: PoolMeta; claude: PoolMeta };
  modelAliases?: Record<string, string>;
  lang?: AppLang;
}

interface AggregatedBucket {
  t0: number;
  t1: number;
  knownBp: number;
  unlinkedBp: number;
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

const MODEL_FAMILY_CACHE = new Map<string, string>();

function modelToFamily(model: string): string {
  const key = model || "";
  const hit = MODEL_FAMILY_CACHE.get(key);
  if (hit !== undefined) return hit;
  const m = key.toLowerCase();
  let res: string;
  if (m.includes("6.3") && m.includes("astra")) res = "6.3-Astra";
  else if (m.includes("6.2") && m.includes("astra")) res = "6.2-Astra";
  else if (m.includes("6.2") && m.includes("sol")) res = "6.2-Sol";
  else if (m.includes("6.1") && m.includes("terra")) res = "6.1-Terra";
  else if (m.includes("6.1") && m.includes("sol")) res = "6.1-Sol";
  else if (m.includes("neon")) res = "G4-Neon";
  else if (m.includes("carbon")) res = "G4-Carbon";
  else if (m.includes("hydrogen")) res = "G4-Hydrogen";
  else if (m.includes("orchestrator")) res = "Orchestrator";
  else if (m.includes("2.5-pro")) res = "G-2.5-Pro";
  else if (m.includes("flash")) res = "Flash";
  else if (m.includes("opus")) res = "Opus";
  else if (m.includes("sonnet")) res = "Sonnet";
  else if (m.includes("haiku")) res = "Haiku";
  else if (m === "gpt-5" || m.startsWith("gpt-5-")) res = "GPT-5";
  else if (m === "gpt-4.1" || m.startsWith("gpt-4.1-")) res = "GPT-4.1";
  else if (m === "codex") res = "Codex";
  else if (m === "gemini") res = "Gemini";
  else {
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
    res = display.length > 13 ? display.slice(0, 13) : display || "Other";
  }
  if (MODEL_FAMILY_CACHE.size > 2048) MODEL_FAMILY_CACHE.clear();
  MODEL_FAMILY_CACHE.set(key, res);
  return res;
}

function getFamilyColor(fam: string): string {
  if (Object.prototype.hasOwnProperty.call(KNOWN_FAMILY_COLORS, fam)) {
    return KNOWN_FAMILY_COLORS[fam];
  }
  let h = 0;
  for (let i = 0; i < fam.length; i++) {
    h = (h * 31 + fam.charCodeAt(i)) >>> 0;
  }
  return FALLBACK_PALETTE[h % FALLBACK_PALETTE.length];
}

export function chooseBucketSec(spanSec: number, density: BucketDensity): number {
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

export function fmtBucketLabel(sec: number): string {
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

export function unlinkedFraction({ knownBp, unlinkedBp, calls }: AggregatedBucket): number {
  if (unlinkedBp <= 0) return 0;
  if (!calls) return 1;
  return Math.min(0.85, Math.max(0.15, unlinkedBp / (knownBp + unlinkedBp)));
}

interface PreClassifiedBucketEvent {
  t: number;
  unlinked: boolean;
  bp: number;
  dur: number;
  fam: string;
}

interface PreAggregatedPoolIndex {
  events: PreClassifiedBucketEvent[];
  buckets: AggregatedBucket[];
}

function compareFamilyEntry(a: [string, number], b: [string, number]): number {
  if (b[1] !== a[1]) return b[1] - a[1];
  return a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0;
}

function buildPreClassifiedPools(
  events: BucketDebitEvent[],
  modelAliases?: Record<string, string>
): Record<"codex" | "gemini" | "claude", PreClassifiedBucketEvent[]> {
  const byPool: Record<"codex" | "gemini" | "claude", PreClassifiedBucketEvent[]> = {
    codex: [],
    gemini: [],
    claude: [],
  };
  const resolveAlias = createModelAliasResolver(modelAliases);
  for (const ev of events) {
    if (ev.pool !== "codex" && ev.pool !== "gemini" && ev.pool !== "claude") continue;
    if (typeof ev.t !== "number" || !Number.isFinite(ev.t)) continue;
    const unlinked = Boolean(ev.unlinked || ev.model === "__unlinked__");
    byPool[ev.pool].push({
      t: ev.t,
      unlinked,
      bp: Math.max(0, ev.bp || 0),
      dur: Math.max(1.0, ev.dur || 6.0),
      fam: unlinked
        ? ""
        : resolveAlias(ev.model, ev.shortName ?? ev.model, modelToFamily(ev.model)),
    });
  }
  for (const key of ["codex", "gemini", "claude"] as const) {
    const arr = byPool[key];
    let sorted = true;
    for (let i = 1; i < arr.length; i++) {
      if (arr[i].t < arr[i - 1].t) {
        sorted = false;
        break;
      }
    }
    if (!sorted) arr.sort((a, b) => a.t - b.t);
  }
  return byPool;
}

function buildPoolBucketIndex(
  events: PreClassifiedBucketEvent[],
  bucketSec: number
): PreAggregatedPoolIndex {
  const bucketByT0 = new Map<number, AggregatedBucket>();
  for (const ev of events) {
    const b0 = Math.floor(ev.t / bucketSec) * bucketSec;
    let b = bucketByT0.get(b0);
    if (!b) {
      b = {
        t0: b0,
        t1: b0 + bucketSec,
        knownBp: 0,
        unlinkedBp: 0,
        calls: 0,
        concurrency: 0,
        callsByFam: Object.create(null) as Record<string, number>,
        bpByFam: Object.create(null) as Record<string, number>,
      };
      bucketByT0.set(b0, b);
    }
    if (ev.unlinked) {
      b.unlinkedBp += ev.bp;
      continue;
    }
    b.knownBp += ev.bp;
    b.calls += 1;
    b.concurrency += ev.dur / bucketSec;
    b.callsByFam[ev.fam] = (b.callsByFam[ev.fam] || 0) + 1;
    b.bpByFam[ev.fam] = (b.bpByFam[ev.fam] || 0) + ev.bp;
  }
  const buckets = Array.from(bucketByT0.values())
    .filter((b) => b.calls > 0 || b.unlinkedBp > 0)
    .sort((a, b) => a.t0 - b.t0);
  return { events, buckets };
}

function slicePreAggregatedBuckets(
  index: PreAggregatedPoolIndex,
  fromUnix: number,
  toUnix: number,
  bucketSec: number
): { buckets: AggregatedBucket[]; families: string[]; maxConc: number; totalCalls: number } {
  if (index.buckets.length === 0 || fromUnix >= toUnix) {
    return { buckets: [], families: [], maxConc: 1.0, totalCalls: 0 };
  }
  const firstB0 = Math.floor(fromUnix / bucketSec) * bucketSec;
  const endStart = Math.floor(toUnix / bucketSec) * bucketSec;
  const lastB0 = endStart === toUnix ? endStart - bucketSec : endStart;

  const partialFirst = fromUnix > firstB0;
  const partialLast = toUnix < lastB0 + bucketSec || endStart === toUnix;
  const interiorStartB0 = partialFirst ? firstB0 + bucketSec : firstB0;
  const interiorEndB0 = partialLast ? lastB0 - bucketSec : lastB0;

  const out: AggregatedBucket[] = [];
  const famTotals = new Map<string, number>();
  let totalCalls = 0;
  let maxConc = 1.0;

  const accumulateEventsInto = (b0: number, loT: number, hiT: number) => {
    const startIdx = lowerBoundT(index.events, loT);
    const endIdx = upperBoundT(index.events, hiT);
    if (startIdx >= endIdx) return;
    let b: AggregatedBucket | null = null;
    for (let i = startIdx; i < endIdx; i++) {
      const ev = index.events[i];
      const evStart = Math.floor(ev.t / bucketSec) * bucketSec;
      const evB0 = evStart === toUnix ? evStart - bucketSec : evStart;
      if (evB0 !== b0) continue;
      if (!b) {
        b = {
          t0: b0,
          t1: b0 + bucketSec,
          knownBp: 0,
          unlinkedBp: 0,
          calls: 0,
          concurrency: 0,
          callsByFam: Object.create(null) as Record<string, number>,
          bpByFam: Object.create(null) as Record<string, number>,
        };
      }
      if (ev.unlinked) {
        b.unlinkedBp += ev.bp;
      } else {
        b.knownBp += ev.bp;
        b.calls += 1;
        b.concurrency += ev.dur / bucketSec;
        b.callsByFam[ev.fam] = (b.callsByFam[ev.fam] || 0) + 1;
        b.bpByFam[ev.fam] = (b.bpByFam[ev.fam] || 0) + ev.bp;
      }
    }
    if (b && b.t1 > fromUnix && b.t0 < toUnix && (b.calls > 0 || b.unlinkedBp > 0)) {
      out.push(b);
      totalCalls += b.calls;
      if (b.concurrency > maxConc) maxConc = b.concurrency;
      for (const [fam, cnt] of Object.entries(b.callsByFam)) {
        famTotals.set(fam, (famTotals.get(fam) || 0) + cnt);
      }
    }
  };

  if (partialFirst) {
    accumulateEventsInto(firstB0, fromUnix, Math.min(toUnix, firstB0 + bucketSec));
  }

  if (interiorStartB0 <= interiorEndB0) {
    // Binary search interior buckets by t0
    let lo = 0;
    let hi = index.buckets.length;
    while (lo < hi) {
      const mid = (lo + hi) >>> 1;
      if (index.buckets[mid].t0 < interiorStartB0) lo = mid + 1;
      else hi = mid;
    }
    for (let i = lo; i < index.buckets.length; i++) {
      const b = index.buckets[i];
      if (b.t0 > interiorEndB0) break;
      if (b.t1 > fromUnix && b.t0 < toUnix) {
        out.push(b);
        totalCalls += b.calls;
        if (b.concurrency > maxConc) maxConc = b.concurrency;
        for (const [fam, cnt] of Object.entries(b.callsByFam)) {
          famTotals.set(fam, (famTotals.get(fam) || 0) + cnt);
        }
      }
    }
  }

  if (partialLast && (!partialFirst || lastB0 !== firstB0)) {
    accumulateEventsInto(lastB0, Math.max(fromUnix, lastB0), toUnix);
  }

  const families = Array.from(famTotals.entries())
    .sort(compareFamilyEntry)
    .map(([fam]) => fam);
  return { buckets: out, families, maxConc, totalCalls };
}

export function aggregatePoolBuckets(
  events: BucketDebitEvent[],
  pool: "codex" | "gemini" | "claude",
  fromUnix: number,
  toUnix: number,
  bucketSec: number,
  modelAliases?: Record<string, string>
): { buckets: AggregatedBucket[]; families: string[]; maxConc: number; totalCalls: number } {
  if (fromUnix >= toUnix) {
    return { buckets: [], families: [], maxConc: 1.0, totalCalls: 0 };
  }
  const map = new Map<number, AggregatedBucket>();
  const famTotals = new Map<string, number>();
  const resolveAlias = createModelAliasResolver(modelAliases);
  let totalCalls = 0;

  for (const ev of events) {
    if (ev.pool !== pool) continue;
    if (typeof ev.t !== "number" || !Number.isFinite(ev.t)) continue;
    if (ev.t < fromUnix || ev.t > toUnix) continue;
    const start = Math.floor(ev.t / bucketSec) * bucketSec;
    // An event exactly on the right boundary belongs to the last visible bucket.
    const b0 = start === toUnix ? start - bucketSec : start;

    let b = map.get(b0);
    if (!b) {
      b = {
        t0: b0,
        t1: b0 + bucketSec,
        knownBp: 0,
        unlinkedBp: 0,
        calls: 0,
        concurrency: 0,
        callsByFam: Object.create(null) as Record<string, number>,
        bpByFam: Object.create(null) as Record<string, number>,
      };
      map.set(b0, b);
    }
    const bp = Math.max(0, ev.bp || 0);
    if (ev.unlinked || ev.model === "__unlinked__") {
      b.unlinkedBp += bp;
      continue;
    }
    const fam = resolveAlias(ev.model, ev.shortName ?? ev.model, modelToFamily(ev.model));
    b.knownBp += bp;
    b.calls += 1;
    b.concurrency += Math.max(1.0, ev.dur || 6.0) / bucketSec;
    b.callsByFam[fam] = (b.callsByFam[fam] || 0) + 1;
    b.bpByFam[fam] = (b.bpByFam[fam] || 0) + bp;
    famTotals.set(fam, (famTotals.get(fam) || 0) + 1);
    totalCalls += 1;
  }

  const buckets = Array.from(map.values())
    .filter((b) => b.t1 > fromUnix && b.t0 < toUnix && (b.calls > 0 || b.unlinkedBp > 0))
    .sort((a, b) => a.t0 - b.t0);
  const families = Array.from(famTotals.entries())
    .sort(compareFamilyEntry)
    .map(([fam]) => fam);
  const maxConc = Math.max(1.0, ...buckets.map((b) => b.concurrency));
  return { buckets, families, maxConc, totalCalls };
}

/**
 * Smooth high-precision official quota pools (Gemini / Claude) without upward
 * reservation-refund hair OR multi-hour flat PAVA shelves:
 * 1) Prefer authoritative `agy_poll` points when present and deduplicate identical timestamps.
 * 2) Split cleanly at true quota resets (at least 5 percentage points) or long offline gaps (>75m).
 * 3) Within each cycle:
 *    - Suppress isolated 1-poll upward glitches (never lifting the upper envelope).
 *    - Compute non-increasing suffix-max upper envelope to identify confirmed unheld
 *      anchor knots (Google `agy usage` can hold a -1.00% reservation for 15-70m and
 *      refund it later; points strictly below a later reading were temporarily held).
 *    - Bridge depressed hold valleys monotonically across time between consecutive
 *      unheld anchors (zero flat PAVA shelves, zero vertical cliffs, MAX_UP = 0%).
 *    - Apply 2-pass endpoint-preserving triangular smooth to soften knot corners.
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
  if (rawPts.length < 2) return rawPts;

  // Split into contiguous reset cycles
  const cycles: Array<Array<{ t: number; v: number }>> = [];
  let cur: Array<{ t: number; v: number }> = [rawPts[0]];
  for (let i = 1; i < rawPts.length; i++) {
    const prev = rawPts[i - 1];
    const p = rawPts[i];
    if (isQuotaReset(p.v - prev.v) || p.t - prev.t > 4500) {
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
    if (n === 1) {
      out.push(cyc[0]);
      continue;
    }
    if (n === 2) {
      out.push({ t: cyc[0].t, v: Math.max(cyc[0].v, cyc[1].v) }, cyc[1]);
      continue;
    }
    // 1. Suppress isolated 1-poll upward glitches so they never lift the suffix-max hull
    const clean = new Float64Array(n);
    clean[0] = cyc[0].v;
    clean[n - 1] = cyc[n - 1].v;
    for (let i = 1; i < n - 1; i++) {
      const nbMax = Math.max(cyc[i - 1].v, cyc[i + 1].v);
      clean[i] = cyc[i].v > nbMax ? nbMax : cyc[i].v;
    }

    // 2. Non-increasing suffix-max upper envelope identifies confirmed unheld anchors
    const suf = new Float64Array(n);
    suf[n - 1] = clean[n - 1];
    for (let i = n - 2; i >= 0; i--) {
      suf[i] = Math.max(clean[i], suf[i + 1]);
    }
    const knots: number[] = [];
    for (let i = 0; i < n; i++) {
      if (clean[i] >= suf[i] - 1e-6) knots.push(i);
    }
    if (knots[0] !== 0) knots.unshift(0);
    if (knots[knots.length - 1] !== n - 1) knots.push(n - 1);

    // 3. Bridge depressed temporary-hold valleys monotonically across time between unheld knots
    let vals = new Float64Array(n);
    for (let k = 0; k < knots.length; k++) {
      const a = knots[k];
      vals[a] = suf[a];
      if (k + 1 < knots.length) {
        const b = knots[k + 1];
        const ta = cyc[a].t;
        const tb = cyc[b].t;
        const va = suf[a];
        const vb = suf[b];
        const dt = Math.max(1e-6, tb - ta);
        for (let i = a + 1; i < b; i++) {
          const frac = (cyc[i].t - ta) / dt;
          vals[i] = va + (vb - va) * frac;
        }
      }
    }

    // 4. 2-pass triangular smooth (strictly preserves monotonicity & endpoints, softens corners)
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

export function sliceForWindow(
  clean: Array<{ t: number; v: number }>,
  fromU: number,
  toU: number,
  nowUnix: number,
  liveRemPct: number | null,
  codex = false,
  liveAnchorTs?: number | null,
  histAnchorTs?: number | null,
  liveFreshOverride?: boolean,
  alreadyOrdered = false
): Array<{ t: number; v: number }> {
  const histEnd = Math.min(toU, nowUnix);
  const src = alreadyOrdered ? clean : sortFinitePoints(clean);
  const startIdx = lowerBoundT(src, fromU);
  const endIdx = upperBoundT(src, histEnd);
  const prior = startIdx > 0 ? { t: src[startIdx - 1].t, v: src[startIdx - 1].v } : null;
  const out: Array<{ t: number; v: number }> = [];
  for (let i = startIdx; i < endIdx; i++) {
    const p = src[i];
    out.push({ t: p.t, v: p.v });
  }
  const lastObsT =
    histAnchorTs !== undefined
      ? histAnchorTs
      : out.length > 0
        ? out[out.length - 1].t
        : prior !== null
          ? prior.t
          : null;
  const hasLive = liveRemPct !== null && Number.isFinite(liveRemPct);
  const liveIsFresh =
    !codex
      ? true
      : liveFreshOverride !== undefined
        ? liveFreshOverride
        : lastObsT === null ||
          liveAnchorTs === null ||
          liveAnchorTs === undefined ||
          !Number.isFinite(liveAnchorTs) ||
          toDeciseconds(liveAnchorTs) >= toDeciseconds(lastObsT);
  const canUseLive = hasLive && liveIsFresh;
  const willAppendLive = nowUnix >= fromU && nowUnix <= toU && hasLive;
  // Never emit a synthetic carry-in boundary point as a standalone fabricated dot inside an empty gap or across a live reset.
  const canCarryPrior =
    prior !== null &&
    fromU <= histEnd &&
    fromU - prior.t <= 24 * 3600 &&
    (out.length === 0 || out[0].t > fromU) &&
    (out.length > 0
      ? !isSeriesBreak(out[0].t - prior.t, out[0].v - prior.v, codex, out[0].v)
      : willAppendLive &&
        fromU - prior.t <= 4500 &&
        nowUnix - prior.t <= 6 * 3600 &&
        (!canUseLive || !isSeriesBreak(nowUnix - prior.t, liveRemPct! - prior.v, codex, liveRemPct!)));
  if (canCarryPrior && prior) {
    out.unshift({ t: fromU, v: prior.v });
  }
  const last = out[out.length - 1];
  if (nowUnix >= fromU && nowUnix <= toU) {
    if (!last) {
      if (canUseLive) out.push({ t: nowUnix, v: liveRemPct! });
    } else if (nowUnix >= last.t) {
      if (nowUnix - last.t > 6 * 3600) {
        if (canUseLive) out.push({ t: nowUnix, v: liveRemPct! });
      } else {
        const vNow = canUseLive ? liveRemPct! : last.v;
        const authoritativeAdvance =
          codex &&
          canUseLive &&
          liveAnchorTs !== null &&
          liveAnchorTs !== undefined &&
          Number.isFinite(liveAnchorTs) &&
          vNow > last.v;
        const rollover =
          canUseLive && (isCodexRollover(last.v, vNow, codex) || authoritativeAdvance);
        const codexFreshDrop =
          codex &&
          canUseLive &&
          vNow < last.v &&
          Math.round(vNow * 10_000) < Math.round(last.v * 10_000);
        if (nowUnix === last.t) {
          if (rollover || codexFreshDrop) out[out.length - 1] = { t: nowUnix, v: vNow };
        } else if (rollover) {
          out.push({ t: nowUnix, v: vNow });
        } else if (nowUnix > last.t) {
          out.push({ t: nowUnix, v: Math.min(last.v, vNow) });
        }
      }
    }
  }
  return out;
}

export function sliceCreditsForWindow(
  clean: Array<{ t: number; v: number }>,
  fromU: number,
  toU: number,
  nowUnix: number,
  liveCredits: number | null | undefined,
  liveAnchorTs?: number | null,
  histCreditsTs?: number | null,
  liveFreshOverride?: boolean,
  alreadyOrdered = false
): Array<{ t: number; v: number }> {
  const histEnd = Math.min(toU, nowUnix);
  const hasLive =
    typeof liveCredits === "number" && Number.isFinite(liveCredits) && liveCredits >= 0;
  const includeLive = nowUnix >= fromU && nowUnix <= toU && hasLive;

  // Step 1 (O(log N) virtual timeline, zero full-array copy): resolve any fresh live replacement
  // or tail extension at `nowUnix` virtually over `src[0..upToNow]` before clipping.
  const src = alreadyOrdered ? clean : sortFinitePoints(clean);
  const upToNow = upperBoundT(src, nowUnix);
  const lastBase = upToNow > 0 ? src[upToNow - 1] : null;
  const lastObsT =
    histCreditsTs !== undefined ? histCreditsTs : lastBase !== null ? lastBase.t : null;
  const liveIsFresh =
    liveFreshOverride !== undefined
      ? liveFreshOverride
      : lastObsT === null ||
        liveAnchorTs === null ||
        liveAnchorTs === undefined ||
        !Number.isFinite(liveAnchorTs) ||
        toDeciseconds(liveAnchorTs) >= toDeciseconds(lastObsT);
  const canUseLive = hasLive && liveIsFresh;

  let replaceLastAtNow: { t: number; v: number } | null = null;
  let appendAtNow: { t: number; v: number } | null = null;
  if (canUseLive) {
    if (lastBase && nowUnix === lastBase.t) {
      replaceLastAtNow = { t: nowUnix, v: liveCredits! };
    } else if (!lastBase) {
      if (includeLive) appendAtNow = { t: nowUnix, v: liveCredits! };
    } else if (
      (includeLive && nowUnix > lastBase.t) ||
      nowUnix - lastBase.t > 2 ||
      Math.round(liveCredits! * 100) !== Math.round(lastBase.v * 100)
    ) {
      appendAtNow = { t: nowUnix, v: liveCredits! };
    }
  } else if (hasLive && includeLive) {
    if (lastBase && nowUnix > lastBase.t && nowUnix - lastBase.t <= 4500) {
      appendAtNow = { t: nowUnix, v: lastBase.v };
    }
  }

  const totalLen = upToNow + (appendAtNow ? 1 : 0);
  const getPt = (idx: number): { t: number; v: number } => {
    if (idx === upToNow && appendAtNow) return appendAtNow;
    if (idx === upToNow - 1 && replaceLastAtNow) return replaceLastAtNow;
    const p = src[idx];
    return { t: p.t, v: p.v };
  };
  const getT = (idx: number): number =>
    idx === upToNow && appendAtNow ? appendAtNow.t : src[idx].t;

  // Step 2: Binary-search [fromU, histEnd] on the virtual timeline.
  let startIdx = 0;
  {
    let lo = 0;
    let hi = totalLen;
    while (lo < hi) {
      const mid = (lo + hi) >>> 1;
      if (getT(mid) < fromU) lo = mid + 1;
      else hi = mid;
    }
    startIdx = lo;
  }
  let endIdx = 0;
  {
    let lo = startIdx;
    let hi = totalLen;
    while (lo < hi) {
      const mid = (lo + hi) >>> 1;
      if (getT(mid) <= histEnd) lo = mid + 1;
      else hi = mid;
    }
    endIdx = lo;
  }

  const prior = startIdx > 0 ? getPt(startIdx - 1) : null;
  const nextAfter = endIdx < totalLen ? getPt(endIdx) : null;
  const out: Array<{ t: number; v: number }> = [];
  for (let i = startIdx; i < endIdx; i++) {
    out.push(getPt(i));
  }

  const origFirst = out[0] ?? null;
  const origLast = out[out.length - 1] ?? null;

  if (prior !== null && fromU <= histEnd && (origFirst === null || origFirst.t > fromU)) {
    const rightAnchor = origFirst ?? nextAfter;
    if (
      rightAnchor !== null &&
      !isCreditsSeriesBreak(rightAnchor.t - prior.t, rightAnchor.v - prior.v)
    ) {
      const span = rightAnchor.t - prior.t;
      const vFrom =
        span > 0
          ? prior.v + ((rightAnchor.v - prior.v) * (fromU - prior.t)) / span
          : prior.v;
      out.unshift({ t: fromU, v: vFrom });
    }
  }

  if (nextAfter !== null && fromU <= histEnd && (origLast === null || origLast.t < histEnd)) {
    const leftAnchor = origLast ?? prior;
    if (
      leftAnchor !== null &&
      !isCreditsSeriesBreak(nextAfter.t - leftAnchor.t, nextAfter.v - leftAnchor.v)
    ) {
      const span = nextAfter.t - leftAnchor.t;
      const vEnd =
        span > 0
          ? leftAnchor.v + ((nextAfter.v - leftAnchor.v) * (histEnd - leftAnchor.t)) / span
          : leftAnchor.v;
      out.push({ t: histEnd, v: vEnd });
    }
  }

  return out;
}

function buildForecastPath(
  nowUnix: number,
  tEnd: number,
  curVal: number | null,
  ratePerH: number,
  rateThreshold: number,
  toX: (t: number) => number,
  toY: (v: number) => number
): string {
  if (
    curVal === null ||
    !Number.isFinite(curVal) ||
    ratePerH <= rateThreshold ||
    tEnd <= nowUnix
  ) {
    return "";
  }
  const xNow = toX(nowUnix);
  const xEnd = toX(tEnd);
  if (curVal <= 0) {
    const y0 = toY(0);
    return `M${xNow.toFixed(1)},${y0.toFixed(1)} L${xEnd.toFixed(1)},${y0.toFixed(1)}`;
  }
  const tZero = nowUnix + (curVal / ratePerH) * 3600;
  if (tZero < tEnd) {
    const y0 = toY(0);
    return `M${xNow.toFixed(1)},${toY(curVal).toFixed(1)} L${toX(tZero).toFixed(1)},${y0.toFixed(1)} L${xEnd.toFixed(1)},${y0.toFixed(1)}`;
  }
  const endVal = Math.max(0, curVal - ratePerH * ((tEnd - nowUnix) / 3600));
  return `M${xNow.toFixed(1)},${toY(curVal).toFixed(1)} L${xEnd.toFixed(1)},${toY(endVal).toFixed(1)}`;
}

function isolatedPoints(
  pts: Array<{ t: number; v: number }>,
  isBreak: (dt: number, dv: number, curV?: number) => boolean
): Array<{ t: number; v: number }> {
  if (pts.length === 0) return [];
  const out: Array<{ t: number; v: number }> = [];
  for (let i = 0; i < pts.length; i++) {
    const prevConn =
      i > 0 && !isBreak(pts[i].t - pts[i - 1].t, pts[i].v - pts[i - 1].v, pts[i].v);
    const nextConn =
      i + 1 < pts.length && !isBreak(pts[i + 1].t - pts[i].t, pts[i + 1].v - pts[i].v, pts[i + 1].v);
    if (!prevConn && !nextConn) {
      out.push(pts[i]);
    }
  }
  return out;
}

function buildContinuousPath(
  pts: Array<{ t: number; v: number }>,
  toX: (t: number) => number,
  toY: (v: number) => number,
  codex = false,
  credits = false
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
    const brk = credits ? isCreditsSeriesBreak(dt, dv) : isSeriesBreak(dt, dv, codex, p.v);
    if (brk) {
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
  baseColor: string,
  codex: boolean,
  credits = false
): Array<{ color: string; pts: Array<{ t: number; v: number }> }> {
  if (pts.length < 2) return [];
  const runs: Array<{ color: string; pts: Array<{ t: number; v: number }> }> = [];
  let bIdx = 0;

  for (let i = 1; i < pts.length; i++) {
    const prev = pts[i - 1];
    const cur = pts[i];
    const dt = cur.t - prev.t;
    const dv = cur.v - prev.v;
    if (credits ? isCreditsSeriesBreak(dt, dv) : isSeriesBreak(dt, dv, codex, cur.v)) {
      continue;
    }
    const midT = 0.5 * (prev.t + cur.t);
    // O(N + B) monotonic bucket cursor (with defensive reset if caller passed unsorted pts).
    if (bIdx > 0 && midT < buckets[bIdx - 1].t1) bIdx = 0;
    while (bIdx < buckets.length && buckets[bIdx].t1 <= midT) bIdx++;
    const bk =
      bIdx < buckets.length && midT >= buckets[bIdx].t0 && midT < buckets[bIdx].t1
        ? buckets[bIdx]
        : undefined;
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

function hasDisconnectedCreditsEndpoint(
  pts: Array<{ t: number; v: number }>,
  nowUnix: number,
  domain: { from: number; to: number },
  curCredits: number | null
): boolean {
  if (curCredits === null || nowUnix < domain.from || nowUnix > domain.to) return false;
  if (pts.length === 0) return true;
  const last = pts[pts.length - 1];
  return last.t < nowUnix && isCreditsSeriesBreak(nowUnix - last.t, curCredits - last.v);
}

function formatRunPath(
  pts: Array<{ t: number; v: number }>,
  toX: (t: number) => number,
  toY: (v: number) => number
): string {
  if (pts.length === 0) return "";
  const cmds: string[] = new Array(pts.length);
  cmds[0] = `M${toX(pts[0].t).toFixed(1)},${toY(pts[0].v).toFixed(1)}`;
  for (let i = 1; i < pts.length; i++) {
    cmds[i] = `L${toX(pts[i].t).toFixed(1)},${toY(pts[i].v).toFixed(1)}`;
  }
  return cmds.join(" ");
}

function buildStaircasePath(
  pts: Array<{ t: number; v: number }>,
  toX: (t: number) => number,
  toY: (v: number) => number
): string {
  if (pts.length < 2) return "";
  const cmds = [`M${toX(pts[0].t).toFixed(1)},${toY(pts[0].v).toFixed(1)}`];
  for (let i = 1; i < pts.length; i++) {
    cmds.push(`H${toX(pts[i].t).toFixed(1)}`);
    if (pts[i].v !== pts[i - 1].v) cmds.push(`V${toY(pts[i].v).toFixed(1)}`);
  }
  return cmds.join(" ");
}

function computeCreditsYDomain(
  pts: Array<{ t: number; v: number }>,
  autoZoom: boolean,
  extraValues: number[] = []
): { minY: number; maxY: number } {
  const vals = pts.map((p) => p.v).concat(extraValues.filter((v) => Number.isFinite(v) && v >= 0));
  if (vals.length === 0) return { minY: 0, maxY: 100 };
  let lo = Infinity;
  let hi = -Infinity;
  for (const v of vals) {
    if (v < lo) lo = v;
    if (v > hi) hi = v;
  }
  if (lo >= hi) {
    const pad = Math.max(25, hi * 0.05);
    return {
      minY: Math.max(0, Math.floor(lo - pad)),
      maxY: Math.ceil(hi + pad),
    };
  }
  const margin = Math.max(10, (hi - lo) * 0.16);
  const minY = !autoZoom && lo < hi * 0.55 ? 0 : Math.max(0, Math.floor(lo - margin));
  const maxY = Math.ceil(hi + margin);
  return { minY, maxY: Math.max(minY + 1, maxY) };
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

export function valueAtTime(
  pts: Array<{ t: number; v: number }>,
  targetT: number,
  isBreak: (dt: number, dv: number) => boolean,
  interpolate = false
): number | null {
  if (!pts.length) return null;
  if (targetT < pts[0].t) {
    return pts[0].t - targetT <= 60 ? pts[0].v : null;
  }
  const last = pts[pts.length - 1];
  if (targetT > last.t) {
    return targetT - last.t <= 60 ? last.v : null;
  }
  let lo = 0;
  let hi = pts.length - 1;
  while (lo < hi) {
    const mid = (lo + hi) >> 1;
    // At a vertical snap, the last point at this timestamp is the confirmed value.
    if (pts[mid].t <= targetT) lo = mid + 1;
    else hi = mid;
  }
  const right = pts[lo];
  if (lo === 0) return right.v;
  const left = pts[lo - 1];
  if (isBreak(right.t - left.t, right.v - left.v)) {
    const dl = Math.abs(targetT - left.t);
    const dr = Math.abs(right.t - targetT);
    if (Math.min(dl, dr) > 60) return null;
    return dl <= dr ? left.v : right.v;
  }
  if (interpolate && right.t > left.t) {
    return left.v + ((right.v - left.v) * (targetT - left.t)) / (right.t - left.t);
  }
  return Math.abs(left.t - targetT) < Math.abs(right.t - targetT) ? left.v : right.v;
}

const SEVEN_DAYS = 7 * 86400;

export function cycleDomain(resetUnix: number | null, nowUnix: number) {
  const to = resetUnix && resetUnix > nowUnix - 86400 ? resetUnix : nowUnix;
  return { from: to - SEVEN_DAYS, to };
}

const SWATCH_WIDTH = 86;
const TITLE_FONT = "700 11px system-ui";
const DETAIL_FONT = "10px monospace";
const FAMILY_FONT = "600 9.5px system-ui";

let measureContext: CanvasRenderingContext2D | null | undefined;
function textWidth(text: string, font: string): number {
  if (measureContext === undefined && typeof document !== "undefined") {
    measureContext = document.createElement("canvas").getContext("2d");
  }
  if (measureContext) {
    measureContext.font = font;
    return Math.ceil(measureContext.measureText(text).width);
  }
  // Server rendering has no canvas. Budget full cells for wide glyphs.
  return Array.from(text).reduce((w, c) => w + (c.charCodeAt(0) < 128 ? 6.5 : 11), 0);
}

function fitLabel(text: string, font: string, width: number): string {
  if (textWidth(text, font) <= width) return text;
  if (width < textWidth("…", font)) return "";
  let prefix = "";
  for (const char of text) {
    if (textWidth(prefix + char + "…", font) > width) break;
    prefix += char;
  }
  return prefix + "…";
}

export const QuotaChart: React.FC<QuotaChartProps> = ({
  series,
  historyCodexStateRev = null,
  historyCodexCreditsMode = null,
  historyCodexCredits = null,
  bucketEvents = [],
  axisMode,
  viewMode,
  density,
  autoZoom,
  show5h,
  rangeFrom,
  rangeTo,
  nowUnix,
  onZoomRange,
  pools,
  modelAliases,
  lang = "zh",
}) => {
  const { t } = useI18n(lang);
  const stripeId = React.useId();
  const unlinkedLabel = `☁ ${t.unlinkedBurn}`;
  const isEn = lang === "en";
  const hostRef = useRef<HTMLDivElement | null>(null);
  const [box, setBox] = useState<{ w: number; h: number }>({ w: 960, h: 420 });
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
      const nh = Math.max(240, Math.floor(r.height));
      setBox((prev) => (prev.w === nw && prev.h === nh ? prev : { w: nw, h: nh }));
    };
    sync();
    const ro = new ResizeObserver(sync);
    ro.observe(el);
    return () => ro.disconnect();
  }, []);

  // Normalize raw series once per prop change (finite timestamps + sorted) so every downstream
  // helper operates on a verified chronological array without re-scanning O(N) sortedness (R30-06/M8).
  const orderedSeries = useMemo(() => chronological(series), [series]);

  // Compare monotonic Codex state revisions when both live and history provide them:
  // a strictly newer live revision invalidates withdrawn cached Codex samples beyond `lastAnchorTs`,
  // while a strictly older live revision is unconditionally treated as stale.
  const codexLiveRevOverride = useMemo<boolean | undefined>(() => {
    const liveRev = pools.codex.stateRev;
    if (
      typeof liveRev === "number" &&
      Number.isFinite(liveRev) &&
      typeof historyCodexStateRev === "number" &&
      Number.isFinite(historyCodexStateRev)
    ) {
      if (liveRev > historyCodexStateRev) return true;
      if (liveRev < historyCodexStateRev) return false;
    }
    return undefined;
  }, [pools.codex.stateRev, historyCodexStateRev]);

  const codexSeries = useMemo(() => {
    const anchorTs = pools.codex.lastAnchorTs;
    if (
      codexLiveRevOverride !== true ||
      anchorTs === null ||
      anchorTs === undefined ||
      !Number.isFinite(anchorTs)
    ) {
      return orderedSeries;
    }
    const liveTick = toDeciseconds(anchorTs);
    const liveRem =
      pools.codex.remPct !== null && Number.isFinite(pools.codex.remPct)
        ? pools.codex.remPct
        : null;
    const liveSrv =
      pools.codex.serverRemInt !== null &&
      pools.codex.serverRemInt !== undefined &&
      Number.isFinite(pools.codex.serverRemInt)
        ? pools.codex.serverRemInt
        : liveRem !== null
          ? Math.round(liveRem)
          : null;
    const liveCr =
      typeof pools.codex.credits === "number" &&
      Number.isFinite(pools.codex.credits) &&
      pools.codex.credits >= 0
        ? pools.codex.credits
        : null;

    let runningAnchorT: number | null = null;
    const sorted = orderedSeries;
    // Fast O(log N) tail check: if no point at or near `anchorTs` needs dropping or replacing,
    // return `orderedSeries` directly (exact same reference!) so cleanCodex / cleanCodexCredits stay memoized.
    const tailStart = Math.max(0, lowerBoundT(sorted, anchorTs - 10));
    let replacedPctAtLiveTick = false;
    let replacedCrAtLiveTick = false;
    let needsMutation = false;
    let scanAnchorT: number | null = null;
    for (let i = tailStart - 1; i >= 0; i--) {
      const p = sorted[i];
      const hasCodexPct =
        (typeof p.codexSmoothPct === "number" && Number.isFinite(p.codexSmoothPct)) ||
        (typeof p.codexServerPct === "number" && Number.isFinite(p.codexServerPct));
      if (!hasCodexPct) continue;
      if (typeof p.codexAnchorTs === "number" && Number.isFinite(p.codexAnchorTs)) {
        scanAnchorT = p.codexAnchorTs;
        break;
      } else if (!p.kind || p.kind === "server_step") {
        scanAnchorT = p.t;
        break;
      }
    }
    const initScanAnchorT = scanAnchorT;
    for (let i = tailStart; i < sorted.length; i++) {
      const p = sorted[i];
      const hasCodexPct =
        (typeof p.codexSmoothPct === "number" && Number.isFinite(p.codexSmoothPct)) ||
        (typeof p.codexServerPct === "number" && Number.isFinite(p.codexServerPct));
      if (hasCodexPct) {
        if (typeof p.codexAnchorTs === "number" && Number.isFinite(p.codexAnchorTs)) {
          scanAnchorT = p.codexAnchorTs;
        } else if (!p.kind || p.kind === "server_step") {
          scanAnchorT = p.t;
        }
      }
      const anchorObs =
        typeof p.codexAnchorTs === "number" && Number.isFinite(p.codexAnchorTs)
          ? p.codexAnchorTs
          : scanAnchorT ?? p.t;
      const obsTick = toDeciseconds(anchorObs);
      if (hasCodexPct && obsTick > liveTick) needsMutation = true;
      const isOfficialAtLiveTick =
        hasCodexPct &&
        obsTick === liveTick &&
        (toDeciseconds(p.t) <= liveTick || !p.kind || p.kind === "server_step");
      if (isOfficialAtLiveTick) {
        if (
          liveSrv !== null &&
          typeof p.codexServerPct === "number" &&
          Number.isFinite(p.codexServerPct) &&
          Math.round(p.codexServerPct) !== Math.round(liveSrv)
        ) {
          replacedPctAtLiveTick = true;
          needsMutation = true;
        }
        if (
          liveRem !== null &&
          typeof p.codexSmoothPct === "number" &&
          Number.isFinite(p.codexSmoothPct) &&
          p.codexSmoothPct < liveRem - 0.01
        ) {
          replacedPctAtLiveTick = true;
          needsMutation = true;
        }
      }
      const creditsObs =
        typeof p.codexCreditsTs === "number" && Number.isFinite(p.codexCreditsTs)
          ? p.codexCreditsTs
          : typeof p.codexAnchorTs === "number" &&
              Number.isFinite(p.codexAnchorTs) &&
              p.codexAnchorTs > p.t
            ? p.codexAnchorTs
            : p.t;
      const crTick = toDeciseconds(creditsObs);
      if (typeof p.codexCredits === "number" && Number.isFinite(p.codexCredits)) {
        if (crTick > liveTick) needsMutation = true;
        if (
          crTick === liveTick &&
          liveCr !== null &&
          Math.round(p.codexCredits * 100) !== Math.round(liveCr * 100)
        ) {
          replacedCrAtLiveTick = true;
          needsMutation = true;
        }
      }
    }
    if (!needsMutation) {
      return orderedSeries;
    }

    runningAnchorT = initScanAnchorT;
    const out = sorted.slice();
    for (let i = tailStart; i < sorted.length; i++) {
      const p = sorted[i];
      const hasCodexPct =
        (typeof p.codexSmoothPct === "number" && Number.isFinite(p.codexSmoothPct)) ||
        (typeof p.codexServerPct === "number" && Number.isFinite(p.codexServerPct));
      if (hasCodexPct) {
        if (typeof p.codexAnchorTs === "number" && Number.isFinite(p.codexAnchorTs)) {
          runningAnchorT = p.codexAnchorTs;
        } else if (!p.kind || p.kind === "server_step") {
          runningAnchorT = p.t;
        }
      }
      const anchorObs =
        typeof p.codexAnchorTs === "number" && Number.isFinite(p.codexAnchorTs)
          ? p.codexAnchorTs
          : runningAnchorT ?? p.t;
      const creditsObs =
        typeof p.codexCreditsTs === "number" && Number.isFinite(p.codexCreditsTs)
          ? p.codexCreditsTs
          : typeof p.codexAnchorTs === "number" &&
              Number.isFinite(p.codexAnchorTs) &&
              p.codexAnchorTs > p.t
            ? p.codexAnchorTs
            : p.t;
      const obsTick = toDeciseconds(anchorObs);
      const ptTick = toDeciseconds(p.t);
      const crTick = toDeciseconds(creditsObs);

      const dropPct =
        hasCodexPct &&
        (obsTick > liveTick || (replacedPctAtLiveTick && obsTick === liveTick && ptTick > liveTick));
      const replacePct =
        hasCodexPct &&
        replacedPctAtLiveTick &&
        obsTick === liveTick &&
        ptTick <= liveTick &&
        liveRem !== null;
      const dropCredits =
        typeof p.codexCredits === "number" &&
        Number.isFinite(p.codexCredits) &&
        (crTick > liveTick ||
          (replacedCrAtLiveTick && crTick === liveTick && ptTick > liveTick) ||
          (replacedPctAtLiveTick && crTick === liveTick && liveCr === null));
      const replaceCredits =
        typeof p.codexCredits === "number" &&
        Number.isFinite(p.codexCredits) &&
        replacedCrAtLiveTick &&
        crTick === liveTick &&
        ptTick <= liveTick &&
        liveCr !== null;

      if (!dropPct && !replacePct && !dropCredits && !replaceCredits) continue;
      out[i] = {
        ...p,
        ...(dropPct
          ? { codexSmoothPct: null, codexServerPct: null, codexAnchorTs: null }
          : replacePct
            ? {
                codexSmoothPct: liveRem,
                codexServerPct: liveSrv,
                codexAnchorTs: anchorTs,
              }
            : {}),
        ...(dropCredits
          ? { codexCredits: null, codexCreditsTs: null }
          : replaceCredits
            ? { codexCredits: liveCr, codexCreditsTs: anchorTs }
            : {}),
      };
    }
    return out;
  }, [
    orderedSeries,
    codexLiveRevOverride,
    pools.codex.lastAnchorTs,
    pools.codex.remPct,
    pools.codex.serverRemInt,
    pools.codex.credits,
  ]);

  // Establish history freshness against `nowUnix` BEFORE deriving reset-aligned viewports,
  // so stale live `resetUnix` metadata cannot clip away a newer confirmed Codex cycle/rollover.
  const codexHistAnchorTs = useMemo(
    () => latestCodexAnchorTs(codexSeries, nowUnix, true),
    [codexSeries, nowUnix]
  );
  const codexHistCreditsTs = useMemo(
    () => latestCodexCreditsTs(codexSeries, nowUnix, true),
    [codexSeries, nowUnix]
  );
  // Treat an empty/outage live snapshot (all live Codex fields missing, R30-07) as unavailable
  // so authoritative history is preserved instead of flipping a credits chart back to percentage.
  const hasLiveCodexSignal = useMemo(() => {
    return (
      (pools.codex.remPct !== null && Number.isFinite(pools.codex.remPct)) ||
      (pools.codex.lastAnchorTs !== null &&
        pools.codex.lastAnchorTs !== undefined &&
        Number.isFinite(pools.codex.lastAnchorTs)) ||
      (pools.codex.stateRev !== null &&
        pools.codex.stateRev !== undefined &&
        Number.isFinite(pools.codex.stateRev)) ||
      typeof pools.codex.creditsMode === "boolean" ||
      (typeof pools.codex.credits === "number" && Number.isFinite(pools.codex.credits))
    );
  }, [
    pools.codex.remPct,
    pools.codex.lastAnchorTs,
    pools.codex.stateRev,
    pools.codex.creditsMode,
    pools.codex.credits,
  ]);
  const codexLiveAnchorFresh = useMemo(() => {
    if (!hasLiveCodexSignal) return false;
    if (codexLiveRevOverride !== undefined) return codexLiveRevOverride;
    const anchorTs = pools.codex.lastAnchorTs;
    return (
      codexHistAnchorTs === null ||
      anchorTs === null ||
      anchorTs === undefined ||
      !Number.isFinite(anchorTs) ||
      toDeciseconds(anchorTs) >= toDeciseconds(codexHistAnchorTs)
    );
  }, [hasLiveCodexSignal, codexLiveRevOverride, codexHistAnchorTs, pools.codex.lastAnchorTs]);

  // Pre-clean full series once per series update
  const cleanCodex = useMemo(() => buildContinuousCodexSeries(codexSeries, true), [codexSeries]);
  const cleanCodexCredits = useMemo(() => buildCodexCreditsSeries(codexSeries, true), [codexSeries]);
  const cleanGemini = useMemo(
    () => smoothHighPrecisionSeries(orderedSeries, (p) => p.geminiWeeklyPct),
    [orderedSeries]
  );
  const cleanGemini5h = useMemo(
    () =>
      orderedSeries
        .filter((p) => typeof p.gemini5hPct === "number" && Number.isFinite(p.gemini5hPct))
        .map((p) => ({ t: p.t, v: p.gemini5hPct! })),
    [orderedSeries]
  );
  const cleanClaude = useMemo(
    () => smoothHighPrecisionSeries(orderedSeries, (p) => p.claudeWeeklyPct),
    [orderedSeries]
  );

  // Resolve per-lane `[from, to]` domains according to `axisMode`
  const domains = useMemo(() => {
    const uFrom = Math.min(rangeFrom, rangeTo - 300);
    const uTo = Math.max(rangeTo, uFrom + 300);
    if (axisMode === "reset_split" || axisMode === "reset_align") {
      // Reject any expired Codex reset deadline that precedes the latest confirmed Codex observation,
      // even when live and history revisions agree (e.g. rollover awaiting its refreshed reset metadata).
      let latestConfirmedCodexTs = codexHistAnchorTs;
      if (
        codexHistCreditsTs !== null &&
        (latestConfirmedCodexTs === null || codexHistCreditsTs > latestConfirmedCodexTs)
      ) {
        latestConfirmedCodexTs = codexHistCreditsTs;
      }
      if (
        codexLiveAnchorFresh &&
        pools.codex.lastAnchorTs !== null &&
        pools.codex.lastAnchorTs !== undefined &&
        Number.isFinite(pools.codex.lastAnchorTs) &&
        (latestConfirmedCodexTs === null || pools.codex.lastAnchorTs > latestConfirmedCodexTs)
      ) {
        latestConfirmedCodexTs = pools.codex.lastAnchorTs;
      }
      const codexResetNotBehindObs =
        pools.codex.resetUnix !== null &&
        Number.isFinite(pools.codex.resetUnix) &&
        (latestConfirmedCodexTs === null ||
          toDeciseconds(pools.codex.resetUnix) >= toDeciseconds(latestConfirmedCodexTs));
      const codexResetForDomain =
        codexResetNotBehindObs &&
        (codexLiveAnchorFresh || pools.codex.resetUnix! >= nowUnix)
          ? pools.codex.resetUnix
          : null;
      return {
        codex: cycleDomain(codexResetForDomain, nowUnix),
        gemini: cycleDomain(pools.gemini.resetUnix, nowUnix),
        claude: cycleDomain(pools.claude.resetUnix, nowUnix),
      };
    }
    return {
      codex: { from: uFrom, to: uTo },
      gemini: { from: uFrom, to: uTo },
      claude: { from: uFrom, to: uTo },
    };
  }, [
    axisMode,
    rangeFrom,
    rangeTo,
    nowUnix,
    pools,
    codexLiveAnchorFresh,
    codexHistAnchorTs,
    codexHistCreditsTs,
  ]);

  const refSpanSec = Math.max(300, domains.codex.to - domains.codex.from);
  const bucketSec = useMemo(() => chooseBucketSec(refSpanSec, density), [refSpanSec, density]);

  const codexPts = useMemo(
    () =>
      sliceForWindow(
        cleanCodex,
        domains.codex.from,
        domains.codex.to,
        nowUnix,
        pools.codex.remPct,
        true,
        pools.codex.lastAnchorTs,
        codexHistAnchorTs,
        codexLiveRevOverride,
        true
      ),
    [
      cleanCodex,
      domains.codex,
      nowUnix,
      pools.codex.remPct,
      pools.codex.lastAnchorTs,
      codexHistAnchorTs,
      codexLiveRevOverride,
    ]
  );
  const codexHistObsTs = useMemo(() => {
    if (codexHistAnchorTs !== null && codexHistCreditsTs !== null) {
      return Math.max(codexHistAnchorTs, codexHistCreditsTs);
    }
    return codexHistAnchorTs ?? codexHistCreditsTs;
  }, [codexHistAnchorTs, codexHistCreditsTs]);
  // Separate confirmed endpoint credits balance from clipped polyline continuity
  // so an offline gap (>75m) preserves the polyline break without hiding the endpoint balance.
  // Allow subsecond history samples up to `nowUnix + 0.999` (matching whole-second `nowUnix`
  // truncation in DashboardWindow) so fresh fractional deductions immediately scale the axis
  // AND update the polyline endpoint & hover tooltip consistently (R29-P2-02 / R31-10).
  const latestHistCredits = useMemo(() => {
    if (
      codexLiveRevOverride !== true &&
      typeof historyCodexCredits === "number" &&
      Number.isFinite(historyCodexCredits) &&
      historyCodexCredits >= 0
    ) {
      return historyCodexCredits;
    }
    const subsecIdx = upperBoundT(cleanCodexCredits, nowUnix + 0.999) - 1;
    return subsecIdx >= 0 ? cleanCodexCredits[subsecIdx].v : null;
  }, [codexLiveRevOverride, historyCodexCredits, cleanCodexCredits, nowUnix]);
  const hasSubsecHistCredits = useMemo(() => {
    if (codexLiveRevOverride === true) return false;
    return (
      upperBoundT(cleanCodexCredits, nowUnix + 0.999) >
      upperBoundT(cleanCodexCredits, nowUnix)
    );
  }, [codexLiveRevOverride, cleanCodexCredits, nowUnix]);
  const codexCreditsPts = useMemo(() => {
    const pts = sliceCreditsForWindow(
      cleanCodexCredits,
      domains.codex.from,
      domains.codex.to,
      nowUnix,
      pools.codex.credits,
      pools.codex.lastAnchorTs,
      codexHistObsTs,
      codexLiveRevOverride,
      true
    );
    // When history leads live with a subsecond deduction in (nowUnix, nowUnix + 0.999],
    // clamp that authoritative deduction onto `nowUnix` so polyline, Y-axis, and tooltip agree (R31-10)
    // without bridging any >75m offline gap.
    if (
      !codexLiveAnchorFresh &&
      hasSubsecHistCredits &&
      latestHistCredits !== null &&
      nowUnix >= domains.codex.from &&
      nowUnix <= domains.codex.to &&
      pts.length > 0
    ) {
      const last = pts[pts.length - 1];
      if (last.t === nowUnix) {
        if (Math.round(last.v * 100) !== Math.round(latestHistCredits * 100)) {
          pts[pts.length - 1] = { t: nowUnix, v: latestHistCredits };
        }
      } else if (
        nowUnix > last.t &&
        !isCreditsSeriesBreak(nowUnix - last.t, latestHistCredits - last.v)
      ) {
        pts.push({ t: nowUnix, v: latestHistCredits });
      }
    }
    return pts;
  }, [
    cleanCodexCredits,
    domains.codex,
    nowUnix,
    pools.codex.credits,
    pools.codex.lastAnchorTs,
    codexHistObsTs,
    codexLiveRevOverride,
    codexLiveAnchorFresh,
    hasSubsecHistCredits,
    latestHistCredits,
  ]);
  const effectiveLiveCodexRemPct = useMemo(() => {
    if (
      codexLiveAnchorFresh &&
      pools.codex.remPct !== null &&
      Number.isFinite(pools.codex.remPct)
    ) {
      return pools.codex.remPct;
    }
    return codexPts.at(-1)?.v ?? null;
  }, [codexLiveAnchorFresh, pools.codex.remPct, codexPts]);
  const effectiveLiveCredits = useMemo(() => {
    if (!hasLiveCodexSignal) {
      return latestHistCredits ?? codexCreditsPts.at(-1)?.v ?? null;
    }
    const anchorTs = pools.codex.lastAnchorTs;
    const fresh =
      codexLiveRevOverride !== undefined
        ? codexLiveRevOverride
        : codexHistObsTs === null ||
          anchorTs === null ||
          anchorTs === undefined ||
          !Number.isFinite(anchorTs) ||
          toDeciseconds(anchorTs) >= toDeciseconds(codexHistObsTs);
    if (fresh && typeof pools.codex.credits === "number" && Number.isFinite(pools.codex.credits)) {
      return pools.codex.credits;
    }
    // Prefer authoritative `latestHistCredits` over whole-second clipped `codexCreditsPts.at(-1)`
    // so subsecond deductions (e.g. t=1200.8 at nowUnix=1200) are reflected immediately (R29-P2-02).
    return latestHistCredits ?? codexCreditsPts.at(-1)?.v ?? null;
  }, [
    hasLiveCodexSignal,
    codexLiveRevOverride,
    codexHistObsTs,
    codexCreditsPts,
    latestHistCredits,
    pools.codex.credits,
    pools.codex.lastAnchorTs,
  ]);
  const codexCreditsAxis = useMemo(() => {
    const includesLiveNow = nowUnix >= domains.codex.from && nowUnix <= domains.codex.to;
    // When the viewport includes `now`, derive live credits mode from whichever endpoint is freshest:
    // prefer explicit live `creditsMode` when fresh, otherwise authoritative backend
    // `historyCodexCreditsMode` (including when live rev == hist rev and optional live mode is
    // omitted, R29-P2-01, or when live polling failed, R30-07), falling back to exact backend
    // deduction-rate semantics (`c > 0 || live >= 0.1 || r1 >= 0.1`).
    let endpointCreditsMode: boolean | undefined;
    if (codexLiveAnchorFresh && typeof pools.codex.creditsMode === "boolean") {
      endpointCreditsMode = pools.codex.creditsMode;
    } else if (includesLiveNow) {
      if (codexLiveRevOverride !== true && typeof historyCodexCreditsMode === "boolean") {
        endpointCreditsMode = historyCodexCreditsMode;
      } else {
        const ordered = codexSeries;
        const endIdx = upperBoundT(ordered, nowUnix + 0.999);
        let latestHistPct: number | null = null;
        let latestHistCr: number | null = null;
        let firstCrT: number | null = null;
        let prevCrX100: number | null = null;
        let sum1hX100 = 0;
        let liveWeighted = 0;
        for (let i = 0; i < endIdx; i++) {
          const p = ordered[i];
          const pct =
            typeof p.codexSmoothPct === "number" && Number.isFinite(p.codexSmoothPct)
              ? p.codexSmoothPct
              : typeof p.codexServerPct === "number" && Number.isFinite(p.codexServerPct)
                ? p.codexServerPct
                : null;
          if (pct !== null) latestHistPct = pct;
          if (
            typeof p.codexCredits === "number" &&
            Number.isFinite(p.codexCredits) &&
            p.codexCredits >= 0
          ) {
            const crObsT =
              typeof p.codexCreditsTs === "number" && Number.isFinite(p.codexCreditsTs)
                ? p.codexCreditsTs
                : p.t;
            const curX100 = Math.round(p.codexCredits * 100);
            if (firstCrT === null) firstCrT = crObsT;
            if (prevCrX100 !== null && curX100 < prevCrX100) {
              const dropX100 = prevCrX100 - curX100;
              if (crObsT > nowUnix - 3600.0 && crObsT <= nowUnix + 2.0) {
                sum1hX100 += dropX100;
              }
              if (crObsT >= nowUnix - 120.0 && crObsT <= nowUnix + 2.0) {
                const age = Math.max(0, nowUnix - crObsT);
                liveWeighted += (dropX100 / 100) * 120.0 * Math.exp(-age / 30.0);
              }
            }
            prevCrX100 = curX100;
            latestHistCr = p.codexCredits;
          }
        }
        if (latestHistPct !== null) {
          const coveredH = Math.min(
            1.0,
            Math.max(0.5, (nowUnix - (firstCrT ?? nowUnix)) / 3600.0)
          );
          const r1 = Math.round(((sum1hX100 / 100) / coveredH) * 10) / 10;
          const liveRate = Math.round((liveWeighted / (1.0 - Math.exp(-4.0))) * 10) / 10;
          const hasActiveCredits =
            latestHistCr !== null && (latestHistCr > 0 || liveRate >= 0.1 || r1 >= 0.1);
          endpointCreditsMode = isCodexRemExhausted(latestHistPct) && hasActiveCredits;
        }
      }
    }
    // O(1) fast path: when viewport includes `now` and endpoint mode is known, no historical scan is needed.
    if (includesLiveNow && typeof endpointCreditsMode === "boolean") {
      return shouldAutoUseCreditsAxis([], codexCreditsPts, endpointCreditsMode, effectiveLiveCredits, true);
    }
    const histEnd = Math.min(domains.codex.to, nowUnix);
    const ordered = codexSeries;
    const startIdx = lowerBoundT(ordered, domains.codex.from);
    const endIdx = upperBoundT(ordered, histEnd);
    let priorPct: { t: number; v: number } | null = null;
    for (let i = startIdx - 1; i >= 0; i--) {
      const v = ordered[i].codexSmoothPct;
      if (typeof v === "number" && Number.isFinite(v)) {
        priorPct = { t: ordered[i].t, v };
        break;
      }
    }
    const rawInWinPct: Array<{ t: number; v: number }> = [];
    for (let i = startIdx; i < endIdx; i++) {
      const v = ordered[i].codexSmoothPct;
      if (typeof v === "number" && Number.isFinite(v)) {
        rawInWinPct.push({ t: ordered[i].t, v });
      }
    }
    if (
      priorPct &&
      domains.codex.from <= histEnd &&
      domains.codex.from - priorPct.t <= 24 * 3600 &&
      (rawInWinPct.length === 0 || rawInWinPct[0].t > domains.codex.from)
    ) {
      rawInWinPct.unshift({ t: domains.codex.from, v: priorPct.v });
    }
    return shouldAutoUseCreditsAxis(
      rawInWinPct,
      codexCreditsPts,
      endpointCreditsMode,
      effectiveLiveCredits,
      includesLiveNow
    );
  }, [
    codexSeries,
    codexCreditsPts,
    domains.codex,
    nowUnix,
    codexLiveAnchorFresh,
    codexLiveRevOverride,
    historyCodexCreditsMode,
    pools.codex.creditsMode,
    effectiveLiveCredits,
  ]);
  const codexStepPts = useMemo(
    () =>
      buildCodexStepPoints(
        codexSeries,
        domains.codex.from,
        domains.codex.to,
        nowUnix,
        pools.codex.serverRemInt,
        pools.codex.lastAnchorTs,
        codexLiveRevOverride,
        true
      ),
    [
      codexSeries,
      domains.codex,
      nowUnix,
      pools.codex.serverRemInt,
      pools.codex.lastAnchorTs,
      codexLiveRevOverride,
    ]
  );
  const geminiPts = useMemo(
    () => sliceForWindow(cleanGemini, domains.gemini.from, domains.gemini.to, nowUnix, pools.gemini.remPct, false, undefined, undefined, undefined, true),
    [cleanGemini, domains.gemini, nowUnix, pools.gemini.remPct]
  );
  const gemini5hPts = useMemo(
    () => sliceForWindow(cleanGemini5h, domains.gemini.from, domains.gemini.to, nowUnix, null, false, undefined, undefined, undefined, true),
    [cleanGemini5h, domains.gemini, nowUnix]
  );
  const claudePts = useMemo(
    () => sliceForWindow(cleanClaude, domains.claude.from, domains.claude.to, nowUnix, pools.claude.remPct, false, undefined, undefined, undefined, true),
    [cleanClaude, domains.claude, nowUnix, pools.claude.remPct]
  );

  // Pre-classify and pre-aggregate bucketEvents ONCE per (bucketEvents, modelAliases, bucketSec),
  // so 1s clock ticks and 120Hz fader scrubs slice ~210 buckets in <0.2ms instead of scanning 100k events!
  const preClassifiedPools = useMemo(
    () => buildPreClassifiedPools(bucketEvents, modelAliases),
    [bucketEvents, modelAliases]
  );
  const preBucketIndices = useMemo(
    () => ({
      codex: buildPoolBucketIndex(preClassifiedPools.codex, bucketSec),
      gemini: buildPoolBucketIndex(preClassifiedPools.gemini, bucketSec),
      claude: buildPoolBucketIndex(preClassifiedPools.claude, bucketSec),
    }),
    [preClassifiedPools, bucketSec]
  );

  const codexBk = useMemo(
    () => slicePreAggregatedBuckets(preBucketIndices.codex, domains.codex.from, Math.min(nowUnix, domains.codex.to), bucketSec),
    [preBucketIndices.codex, domains.codex, nowUnix, bucketSec]
  );
  const geminiBk = useMemo(
    () => slicePreAggregatedBuckets(preBucketIndices.gemini, domains.gemini.from, Math.min(nowUnix, domains.gemini.to), bucketSec),
    [preBucketIndices.gemini, domains.gemini, nowUnix, bucketSec]
  );
  const claudeBk = useMemo(
    () => slicePreAggregatedBuckets(preBucketIndices.claude, domains.claude.from, Math.min(nowUnix, domains.claude.to), bucketSec),
    [preBucketIndices.claude, domains.claude, nowUnix, bucketSec]
  );

  const sharedMaxConc = Math.max(1.0, codexBk.maxConc, geminiBk.maxConc, claudeBk.maxConc);
  const hasClaude = claudePts.length > 0 || claudeBk.buckets.length > 0 || pools.claude.remPct !== null;

  const W = box.w;
  const H = box.h;
  const padL = codexCreditsAxis && viewMode === "buckets" ? 54 : 46;
  const padR = codexCreditsAxis && viewMode === "overlay" ? 54 : 16;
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
        tag: codexCreditsAxis ? "CR" : "GPT",
        color: codexCreditsAxis ? "#F59E0B" : "#4EA8DE",
        isCredits: codexCreditsAxis,
        domain: domains.codex,
        pts: codexCreditsAxis ? codexCreditsPts : codexPts,
        stepPts: codexCreditsAxis ? [] : codexStepPts,
        sub5hPts: [] as Array<{ t: number; v: number }>,
        bk: codexBk,
        weight: hasClaude ? (claudeBk.buckets.length > 0 ? 0.35 : 0.39) : 0.5,
      },
      {
        id: "gemini" as const,
        meta: pools.gemini,
        tag: "GEM",
        color: "#3DD598",
        isCredits: false,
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
              isCredits: false,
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
    codexCreditsAxis,
    codexCreditsPts,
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
    const all = codexCreditsAxis
      ? [...geminiPts, ...claudePts]
      : [...codexPts, ...codexStepPts, ...geminiPts, ...claudePts];
    return computeYDomain(all, autoZoom);
  }, [codexCreditsAxis, codexPts, codexStepPts, geminiPts, claudePts, autoZoom]);
  const overlayCreditsDomain = useMemo(() => {
    if (!codexCreditsAxis) return null;
    const curCr = effectiveLiveCredits;
    const crRate = pools.codex.creditsRatePerH ?? 0;
    const extras: number[] = [];
    if (curCr !== null && nowUnix >= domains.codex.from && nowUnix <= domains.codex.to) {
      extras.push(curCr);
    }
    if (
      curCr !== null &&
      crRate > 0.05 &&
      nowUnix >= domains.codex.from &&
      nowUnix < domains.codex.to - 60
    ) {
      extras.push(Math.max(0, curCr - crRate * ((domains.codex.to - nowUnix) / 3600)));
    }
    return computeCreditsYDomain(codexCreditsPts, autoZoom, extras);
  }, [codexCreditsAxis, codexCreditsPts, autoZoom, effectiveLiveCredits, pools.codex.creditsRatePerH, domains.codex, nowUnix]);

  const tooltipData = useMemo(() => {
    if (!hoverInfo) return null;
    const evalLane = (lane: (typeof lanes)[number]) => {
      const tAt =
        axisMode === "reset_align" && hoverInfo.relSecLeft !== undefined
          ? lane.domain.to - hoverInfo.relSecLeft
          : hoverInfo.t;
      const nearDisconnectedCr =
        lane.isCredits &&
        hasDisconnectedCreditsEndpoint(lane.pts, nowUnix, lane.domain, effectiveLiveCredits) &&
        Math.abs(lane.toX(tAt) - lane.toX(nowUnix)) <= 8;
      let isFuture = tAt > nowUnix + 30;
      let val: number | null = null;
      if (isFuture && lane.isCredits) {
        const curCr = effectiveLiveCredits;
        const crRate = lane.meta.creditsRatePerH ?? 0;
        if (curCr !== null && crRate > 0.05) {
          val = Math.max(0, curCr - crRate * ((tAt - nowUnix) / 3600));
        } else if (nearDisconnectedCr) {
          // Honor 8px pixel-radius hit testing even slightly right of `nowUnix` on wide domains (R31-11).
          val = effectiveLiveCredits;
          isFuture = false;
        }
      } else if (isFuture && lane.meta.ratePctPerH > 0) {
        const curPct = lane.id === "codex" ? effectiveLiveCodexRemPct : lane.meta.remPct;
        if (curPct !== null) {
          val = Math.max(0, curPct - lane.meta.ratePctPerH * ((tAt - nowUnix) / 3600));
        }
      } else if (!isFuture) {
        const isBreak = lane.isCredits
          ? isCreditsSeriesBreak
          : (dt: number, dv: number) => isSeriesBreak(dt, dv, lane.id === "codex");
        val = valueAtTime(lane.pts, tAt, isBreak, lane.isCredits);
        if (val === null && nearDisconnectedCr) {
          val = effectiveLiveCredits;
        }
      }
      const bk = tAt > nowUnix ? null : lane.bk.buckets.find(
        (b) => tAt >= b.t0 && (tAt < b.t1 || (tAt === Math.min(nowUnix, lane.domain.to) && tAt === b.t1))
      ) ?? null;
      return { lane, tAt, isFuture, val, bk };
    };
    const items = lanes.map(evalLane);
    const activeLane = lanes[hoverInfo.laneIdx] || lanes[0];
    const anchorX =
      axisMode === "reset_align" && hoverInfo.relSecLeft !== undefined
        ? padL + (1 - hoverInfo.relSecLeft / SEVEN_DAYS) * plotW
        : activeLane.toX(hoverInfo.t);
    return { items, anchorX, primaryT: hoverInfo.t, relSecLeft: hoverInfo.relSecLeft };
  }, [hoverInfo, lanes, axisMode, nowUnix, padL, plotW, effectiveLiveCredits, effectiveLiveCodexRemPct]);

  // Precompute expensive per-lane SVG curve geometry decoupled from `hoverInfo` & `dragState` (H6)
  // so 120Hz mouse hover / drag-to-zoom never re-runs curve coloring or SVG path formatting.
  const laneGeometries = useMemo(
    () =>
      lanes.map((lane) => {
        const nowInLane = nowUnix >= lane.domain.from && nowUnix <= lane.domain.to;
        const xNow = lane.toX(nowUnix);
        const futureShadeX = Math.max(padL, Math.min(padL + plotW, xNow));
        const hasFuture = nowUnix < lane.domain.to - 60;

        const curCredits = lane.isCredits ? effectiveLiveCredits : null;
        const creditsRate = lane.isCredits ? (lane.meta.creditsRatePerH ?? 0) : 0;
        const forecastCreditsEnd =
          lane.isCredits && hasFuture && nowInLane && curCredits !== null && creditsRate > 0.05
            ? Math.max(0, curCredits - creditsRate * ((lane.domain.to - nowUnix) / 3600))
            : null;

        const dom = lane.isCredits
          ? computeCreditsYDomain(
              lane.pts,
              autoZoom,
              [
                ...(curCredits !== null && nowInLane ? [curCredits] : []),
                ...(forecastCreditsEnd !== null ? [forecastCreditsEnd] : []),
              ]
            )
          : computeYDomain(
              lane.stepPts.length ? lane.pts.concat(lane.stepPts) : lane.pts,
              autoZoom
            );
        const toY = (v: number) =>
          lane.plotY0 +
          (1 -
            (Math.max(dom.minY, Math.min(dom.maxY, v)) - dom.minY) /
              Math.max(0.5, dom.maxY - dom.minY)) *
            lane.plotH;
        const yTicks = [dom.minY, (dom.minY + dom.maxY) / 2, dom.maxY];
        const laneBreak = lane.isCredits
          ? isCreditsSeriesBreak
          : (dt: number, dv: number, curV?: number) => isSeriesBreak(dt, dv, lane.id === "codex", curV);
        const coloredRuns = buildColoredSegments(
          lane.pts,
          lane.bk.buckets,
          sharedMaxConc,
          lane.color,
          lane.id === "codex" && !lane.isCredits,
          lane.isCredits
        );
        const coloredPaths = coloredRuns.map((run) => ({
          color: run.color,
          d: formatRunPath(run.pts, lane.toX, toY),
        }));
        const isolatedDots = isolatedPoints(lane.pts, laneBreak);
        if (
          lane.isCredits &&
          curCredits !== null &&
          hasDisconnectedCreditsEndpoint(lane.pts, nowUnix, lane.domain, curCredits)
        ) {
          isolatedDots.push({ t: nowUnix, v: curCredits });
        }
        const stepPath =
          !lane.isCredits && lane.stepPts.length >= 2
            ? buildStaircasePath(lane.stepPts, lane.toX, toY)
            : "";
        const sub5hPath =
          show5h && lane.sub5hPts.length >= 2
            ? buildContinuousPath(lane.sub5hPts, lane.toX, toY)
            : "";

        const curRemPct = lane.id === "codex" ? effectiveLiveCodexRemPct : lane.meta.remPct;
        const forecastD =
          hasFuture && nowInLane
            ? lane.isCredits
              ? buildForecastPath(nowUnix, lane.domain.to, curCredits, creditsRate, 0.05, lane.toX, toY)
              : buildForecastPath(
                  nowUnix,
                  lane.domain.to,
                  curRemPct,
                  lane.meta.ratePctPerH,
                  0.005,
                  lane.toX,
                  toY
                )
            : "";
        return {
          nowInLane,
          xNow,
          futureShadeX,
          hasFuture,
          dom,
          toY,
          yTicks,
          laneBreak,
          coloredPaths,
          isolatedDots,
          stepPath,
          sub5hPath,
          forecastD,
        };
      }),
    [
      lanes,
      nowUnix,
      padL,
      plotW,
      effectiveLiveCredits,
      effectiveLiveCodexRemPct,
      autoZoom,
      sharedMaxConc,
      show5h,
    ]
  );

  // Precompute Overlay mode SVG paths & percentage/credits forecasts decoupled from hover/drag (R31-08 / R31-13).
  const overlayGeometry = useMemo(() => {
    if (viewMode !== "overlay") return null;
    const plotY0 = padT + 6;
    const plotY1 = H - 24;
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
    const codexStepD = !codexCreditsAxis
      ? buildStaircasePath(codexStepPts, lanes[0].toX, toY)
      : "";
    const gemini5hD = show5h ? buildContinuousPath(gemini5hPts, lanes[1].toX, toY) : "";
    const claudeD = lanes[2] ? buildContinuousPath(claudePts, lanes[2].toX, toY) : "";
    const geminiD = buildContinuousPath(geminiPts, lanes[1].toX, toY);
    const codexPctD = !codexCreditsAxis
      ? buildContinuousPath(codexPts, lanes[0].toX, toY, true)
      : "";
    const codexPctDots = !codexCreditsAxis
      ? isolatedPoints(codexPts, (dt, dv, curV) => isSeriesBreak(dt, dv, true, curV))
      : [];
    // Sustained-rate percentage forecasts for all applicable percentage pools in Overlay mode (R31-08).
    const pctForecasts: Array<{ id: string; color: string; d: string }> = [];
    for (const lane of lanes) {
      if (lane.isCredits) continue;
      const nowInLane = nowUnix >= lane.domain.from && nowUnix <= lane.domain.to;
      const hasFuture = nowUnix < lane.domain.to - 60;
      if (!nowInLane || !hasFuture) continue;
      const curRemPct = lane.id === "codex" ? effectiveLiveCodexRemPct : lane.meta.remPct;
      const d = buildForecastPath(
        nowUnix,
        lane.domain.to,
        curRemPct,
        lane.meta.ratePctPerH,
        0.005,
        lane.toX,
        toY
      );
      if (d) pctForecasts.push({ id: lane.id, color: lane.color, d });
    }
    let creditsOverlay: {
      toCrY: (v: number) => number;
      crTicks: number[];
      crPath: string;
      crDots: Array<{ t: number; v: number }>;
      crForecast: string;
      hasDisconnectedEndpoint: boolean;
    } | null = null;
    if (codexCreditsAxis && overlayCreditsDomain) {
      const toCrY = (v: number) =>
        plotY0 +
        (1 -
          (Math.max(overlayCreditsDomain.minY, Math.min(overlayCreditsDomain.maxY, v)) -
            overlayCreditsDomain.minY) /
            Math.max(0.5, overlayCreditsDomain.maxY - overlayCreditsDomain.minY)) *
          plotH;
      const crTicks = [0, 0.5, 1].map(
        (f) => overlayCreditsDomain.minY + (overlayCreditsDomain.maxY - overlayCreditsDomain.minY) * f
      );
      const crPath = buildContinuousPath(codexCreditsPts, lanes[0].toX, toCrY, false, true);
      const curCr = effectiveLiveCredits;
      const crDots = isolatedPoints(codexCreditsPts, isCreditsSeriesBreak);
      const hasDisconnectedEndpoint = hasDisconnectedCreditsEndpoint(
        codexCreditsPts,
        nowUnix,
        lanes[0].domain,
        curCr
      );
      if (curCr !== null && hasDisconnectedEndpoint) {
        crDots.push({ t: nowUnix, v: curCr });
      }
      const crRate = pools.codex.creditsRatePerH ?? 0;
      const crForecast =
        nowUnix >= lanes[0].domain.from && nowUnix < lanes[0].domain.to - 60
          ? buildForecastPath(nowUnix, lanes[0].domain.to, curCr, crRate, 0.05, lanes[0].toX, toCrY)
          : "";
      creditsOverlay = {
        toCrY,
        crTicks,
        crPath,
        crDots,
        crForecast,
        hasDisconnectedEndpoint,
      };
    }
    return {
      plotY0,
      plotY1,
      toY,
      yTicks,
      codexStepD,
      gemini5hD,
      claudeD,
      geminiD,
      codexPctD,
      codexPctDots,
      pctForecasts,
      creditsOverlay,
    };
  }, [
    viewMode,
    padT,
    H,
    overlayDomain,
    overlayCreditsDomain,
    codexCreditsAxis,
    codexStepPts,
    gemini5hPts,
    claudePts,
    geminiPts,
    codexPts,
    codexCreditsPts,
    lanes,
    show5h,
    nowUnix,
    effectiveLiveCredits,
    effectiveLiveCodexRemPct,
    pools.codex.creditsRatePerH,
  ]);

  const hasCurve = lanes.some((lane) => {
    const isBreak = lane.isCredits
      ? isCreditsSeriesBreak
      : (dt: number, dv: number) => isSeriesBreak(dt, dv, lane.id === "codex");
    const hasSeg = lane.pts.some(
      (p, i) => i > 0 && !isBreak(p.t - lane.pts[i - 1].t, p.v - lane.pts[i - 1].v)
    );
    const hasIsolatedCredits =
      lane.isCredits &&
      (lane.pts.length >= 1 ||
        (effectiveLiveCredits !== null &&
          nowUnix >= lane.domain.from &&
          nowUnix <= lane.domain.to));
    const curRemPct = lane.id === "codex" ? effectiveLiveCodexRemPct : lane.meta.remPct;
    const hasForecast =
      nowUnix >= lane.domain.from &&
      nowUnix < lane.domain.to - 60 &&
      (lane.isCredits
        ? effectiveLiveCredits !== null && (lane.meta.creditsRatePerH ?? 0) > 0.05
        : curRemPct !== null && lane.meta.ratePctPerH > 0.005);
    return (
      hasSeg ||
      hasIsolatedCredits ||
      hasForecast ||
      lane.stepPts.length >= 2 ||
      (show5h && lane.sub5hPts.length >= 2)
    );
  });
  const hasActivity = viewMode === "buckets" && lanes.some(({ bk }) =>
    bk.buckets.some((b) => b.calls > 0 || b.unlinkedBp > 0)
  );
  const noData = !hasCurve && !hasActivity;

  return (
    <div ref={hostRef} className="quota-plot relative flex-1 min-h-[260px] w-full">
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
            <defs>
              <pattern id={stripeId} width={6} height={6} patternUnits="userSpaceOnUse" patternTransform="rotate(35)">
                <rect width={6} height={6} fill="#F472B6" opacity={0.13} />
                <rect width={1.5} height={6} fill="#F472B6" opacity={0.34} />
              </pattern>
            </defs>
            <rect x={0} y={0} width={W} height={H} fill="#0E1014" rx={4} />

            {viewMode === "buckets" ? (
              <>
                {lanes.map((lane, laneIdx) => {
                  const {
                    nowInLane,
                    xNow,
                    futureShadeX,
                    hasFuture,
                    dom,
                    toY,
                    yTicks,
                    laneBreak,
                    coloredPaths,
                    isolatedDots,
                    stepPath,
                    sub5hPath,
                    forecastD,
                  } = laneGeometries[laneIdx];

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

                  const title = fitLabel(lane.meta.name, TITLE_FONT, Math.min(130, plotW / 2));
                  const detailX = 19 + textWidth(title, TITLE_FONT) + 12;
                  const axisTag = lane.isCredits ? t.creditsAxis : lane.tag;
                  const span = axisMode === "unified" ? "" : ` · ${fmtSpanCompact(lane.domain.from, lane.domain.to)}`;
                  const calls = lane.bk.totalCalls ? ` · ${lane.bk.totalCalls}${t.callsUnit}` : "";
                  const detail = fitLabel(axisTag + span + calls, DETAIL_FONT, plotW - detailX - 4);
                  const available = plotW - detailX - textWidth(detail, DETAIL_FONT) - 16;
                  const maxSwatches = Math.max(0, Math.min(5, Math.floor(available / SWATCH_WIDTH)));
                  const hasUnlinked = maxSwatches > 0 && lane.bk.buckets.some((bk) => bk.unlinkedBp > 0);
                  const swatches = lane.bk.families
                    .slice(0, maxSwatches - Number(hasUnlinked))
                    .map((label) => ({ label, color: getFamilyColor(label) }));
                  if (hasUnlinked) swatches.push({ label: unlinkedLabel, color: "#F472B6" });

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
                        style={{ font: TITLE_FONT }}
                        fill="#EDF0F5"
                      >
                        {title}
                      </text>
                      <text
                        x={padL + detailX}
                        y={lane.y0 + 14.5}
                        style={{ font: DETAIL_FONT }}
                        fill="#7D8799"
                      >
                        {detail}
                      </text>

                      {/* Right-Aligned Dynamic Model-Family Swatches */}
                      {swatches.length > 0 && (
                        <g
                          transform={`translate(${
                            padL + plotW - swatches.length * SWATCH_WIDTH - 4
                          }, ${lane.y0 + 6})`}
                        >
                          {swatches.map(({ label, color }, idx) => (
                            <g key={label} transform={`translate(${idx * SWATCH_WIDTH}, 0)`}>
                              <rect
                                x={0}
                                y={1}
                                width={8}
                                height={8}
                                rx={1.5}
                                fill={color}
                                opacity={0.88}
                              />
                              <text
                                x={11}
                                y={8.5}
                                style={{ font: FAMILY_FONT }}
                                fill="#9AA3B2"
                              >
                                {fitLabel(label, FAMILY_FONT, SWATCH_WIDTH - 16)}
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
                        const x1 = Math.min(padL + plotW, lane.toX(bk.t1), xNow);
                        const rawW = x1 - x0;
                        if (rawW <= 0) return null;
                        const bw = rawW > 2.4 ? rawW - 0.6 : rawW;
                        const activeFams = lane.bk.families.filter(
                          (f) => (bk.callsByFam[f] || 0) > 0
                        );
                        const unlinkedH = lane.plotH * unlinkedFraction(bk);
                        const knownH = lane.plotH - unlinkedH;
                        let curBottom = lane.plotY1;
                        return (
                          <g key={`${lane.id}-bk-${bk.t0}`}>
                            {unlinkedH > 0 && (
                              <rect x={x0} y={lane.plotY0} width={bw} height={unlinkedH} fill={`url(#${stripeId})`} />
                            )}
                            {activeFams.map((fam, fIdx) => {
                              const w = bk.callsByFam[fam] || 0;
                              const isLast = fIdx === activeFams.length - 1;
                              const nextTop = isLast
                                ? lane.plotY0 + unlinkedH
                                : curBottom - (w / bk.calls) * knownH;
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
                              fill={lane.isCredits ? "#E6B84C" : "#788296"}
                              fontSize={10}
                              className="tabular-nums font-mono"
                            >
                              {lane.isCredits ? fmtCreditsAxis(val, dom.maxY - dom.minY) : `${val.toFixed(0)}%`}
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
                          strokeOpacity={0.32}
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
                      {coloredPaths.map((run, rIdx) => (
                        <path
                          key={`${lane.id}-run-${rIdx}`}
                          d={run.d}
                          fill="none"
                          stroke={run.color}
                          strokeWidth={2.2}
                          strokeLinecap="round"
                          strokeLinejoin="round"
                        />
                      ))}
                      {isolatedDots.map((p, dIdx) => (
                        <circle
                          key={`${lane.id}-dot-${dIdx}`}
                          cx={lane.toX(p.t)}
                          cy={toY(p.v)}
                          r={3.0}
                          fill={lane.color}
                          stroke="#0E1014"
                          strokeWidth={1.2}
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
                          {(() => {
                            let hv =
                              laneHoverT <= nowUnix + 30 && lane.pts.length > 0
                                ? valueAtTime(lane.pts, laneHoverT, laneBreak, lane.isCredits)
                                : null;
                            let dotX = laneHoverX;
                            if (
                              hv === null &&
                              lane.isCredits &&
                              hasDisconnectedCreditsEndpoint(
                                lane.pts,
                                nowUnix,
                                lane.domain,
                                effectiveLiveCredits
                              ) &&
                              Math.abs(laneHoverX - xNow) <= 8
                            ) {
                              hv = effectiveLiveCredits;
                              dotX = xNow;
                            }
                            if (hv === null) return null;
                            return (
                              <circle
                                cx={dotX}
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
              /* Overlay Mode (memoized geometry decoupled from hover renders, R31-08/R31-13) */
              overlayGeometry &&
              (() => {
                const {
                  plotY0,
                  plotY1,
                  toY,
                  yTicks,
                  codexStepD,
                  gemini5hD,
                  claudeD,
                  geminiD,
                  codexPctD,
                  codexPctDots,
                  pctForecasts,
                  creditsOverlay,
                } = overlayGeometry;
                const baseLane = lanes[0];
                const ovHoverX =
                  hoverInfo && hoverInfo.t >= baseLane.domain.from && hoverInfo.t <= baseLane.domain.to
                    ? baseLane.toX(hoverInfo.t)
                    : null;
                const ovCrXNow = baseLane.toX(nowUnix);
                const ovDisconnectedHover =
                  ovHoverX !== null &&
                  creditsOverlay !== null &&
                  creditsOverlay.hasDisconnectedEndpoint &&
                  effectiveLiveCredits !== null &&
                  Math.abs(ovHoverX - ovCrXNow) <= 8;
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
                    {codexStepD && (
                      <path
                        d={codexStepD}
                        fill="none"
                        stroke="#7FC3EC"
                        strokeOpacity={0.32}
                        strokeWidth={1.15}
                        strokeDasharray="4 3"
                      />
                    )}
                    {gemini5hD && (
                      <path
                        d={gemini5hD}
                        fill="none"
                        stroke="#7CE5BA"
                        strokeOpacity={0.55}
                        strokeWidth={1.3}
                        strokeDasharray="4 3"
                      />
                    )}
                    {pctForecasts.map((fc) => (
                      <path
                        key={`ov-fc-${fc.id}`}
                        d={fc.d}
                        fill="none"
                        stroke={fc.color}
                        strokeOpacity={0.55}
                        strokeWidth={1.5}
                        strokeDasharray="5 3.5"
                      />
                    ))}
                    {claudeD && (
                      <path
                        d={claudeD}
                        fill="none"
                        stroke="#E58E52"
                        strokeWidth={2.1}
                        strokeLinejoin="round"
                        strokeLinecap="round"
                      />
                    )}
                    <path
                      d={geminiD}
                      fill="none"
                      stroke="#3DD598"
                      strokeWidth={2.1}
                      strokeLinejoin="round"
                      strokeLinecap="round"
                    />
                    {creditsOverlay && overlayCreditsDomain ? (
                      <>
                        <text
                          x={padL + plotW + 6}
                          y={plotY0 - 6}
                          textAnchor="start"
                          fill="#E6B84C"
                          fontSize={9}
                          fontWeight={700}
                          className="font-mono"
                        >
                          cr
                        </text>
                        {creditsOverlay.crTicks.map((val, i) => (
                          <text
                            key={`cr-y-${i}`}
                            x={padL + plotW + 6}
                            y={creditsOverlay.toCrY(val) + 3.5}
                            textAnchor="start"
                            fill="#E6B84C"
                            fontSize={10}
                            className="tabular-nums font-mono"
                          >
                            {fmtCreditsAxis(val, overlayCreditsDomain.maxY - overlayCreditsDomain.minY)}
                          </text>
                        ))}
                        {creditsOverlay.crForecast && (
                          <path
                            d={creditsOverlay.crForecast}
                            fill="none"
                            stroke="#F59E0B"
                            strokeOpacity={0.55}
                            strokeWidth={1.5}
                            strokeDasharray="5 3.5"
                          />
                        )}
                        {creditsOverlay.crPath.includes("L") && (
                          <path
                            d={creditsOverlay.crPath}
                            fill="none"
                            stroke="#F59E0B"
                            strokeWidth={2.2}
                            strokeLinejoin="round"
                            strokeLinecap="round"
                          />
                        )}
                        {creditsOverlay.crDots.map((p, dIdx) => (
                          <circle
                            key={`ov-cr-dot-${dIdx}`}
                            cx={lanes[0].toX(p.t)}
                            cy={creditsOverlay.toCrY(p.v)}
                            r={3.0}
                            fill="#F59E0B"
                            stroke="#0E1014"
                            strokeWidth={1.2}
                          />
                        ))}
                      </>
                    ) : (
                      <>
                        <path
                          d={codexPctD}
                          fill="none"
                          stroke="#4EA8DE"
                          strokeWidth={2.2}
                          strokeLinejoin="round"
                          strokeLinecap="round"
                        />
                        {codexPctDots.map((p, dIdx) => (
                          <circle
                            key={`ov-codex-dot-${dIdx}`}
                            cx={lanes[0].toX(p.t)}
                            cy={toY(p.v)}
                            r={3.0}
                            fill="#4EA8DE"
                            stroke="#0E1014"
                            strokeWidth={1.2}
                          />
                        ))}
                      </>
                    )}
                    {ovHoverX !== null && (
                      <g pointerEvents="none">
                        <line
                          x1={ovHoverX}
                          x2={ovHoverX}
                          y1={plotY0}
                          y2={plotY1}
                          stroke="rgba(230,184,76,0.55)"
                          strokeWidth={1.1}
                          strokeDasharray="3 3"
                        />
                        {ovDisconnectedHover && creditsOverlay && effectiveLiveCredits !== null && (
                          <circle
                            cx={ovCrXNow}
                            cy={creditsOverlay.toCrY(effectiveLiveCredits)}
                            r={3.8}
                            fill="#F59E0B"
                            stroke="#0E1014"
                            strokeWidth={1.5}
                          />
                        )}
                      </g>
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
                    {lane.isCredits
                      ? isFuture
                        ? `≈${fmtCreditsHero(val)}`
                        : `${fmtCreditsNumber(val)}cr`
                      : isFuture
                        ? `≈${val.toFixed(1)}%`
                        : `${val.toFixed(2)}%`}
                  </span>
                </div>
              ) : null
            )}
            {tooltipData.items.some((x) => x.bk !== null) && (
              <div className="pt-1 border-t border-white/[0.08] space-y-0.5 text-[10px] font-mono text-[#A8B4C8]">
                {tooltipData.items
                  .map(({ lane, bk }) => {
                    if (!bk) return null;
                    const topFams = Object.entries(bk.callsByFam)
                      .sort((a, b) => b[1] - a[1])
                      .slice(0, 2)
                      .map(([f, n]) => `${f}×${n}`)
                      .join(" ");
                    return (
                      <div key={lane.id} className="flex items-center justify-between gap-2">
                        <span style={{ color: lane.color }}>
                          {lane.tag} {fmtBucketLabel(bucketSec)}
                        </span>
                        <div className="min-w-0 text-right">
                          {bk.calls > 0 && (
                            <div className="text-[#DCE3F0] truncate">{topFams} · {bk.concurrency.toFixed(1)}x</div>
                          )}
                          {bk.unlinkedBp > 0 && (
                            <div className="text-[#F472B6] whitespace-nowrap">
                              {unlinkedLabel} -{(bk.unlinkedBp / 100).toFixed(2)}%
                            </div>
                          )}
                        </div>
                      </div>
                    );
                  })}
              </div>
            )}
          </div>
        )}
    </div>
  );
};
