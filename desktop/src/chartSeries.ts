import type { HistorySeriesPoint } from "./types";
import { isCodexRemExhausted } from "./creditsFormat.ts";

type Point = { t: number; v: number };

/** Canonical decisecond timestamp matching backend `deciseconds(ts_sec)` (half away from zero). */
export function toDeciseconds(tsSec: number): number {
  return tsSec < 0 ? -Math.round(-tsSec * 10) : Math.round(tsSec * 10);
}

function isSortedFiniteByT<T extends { t: number }>(series: T[]): boolean {
  if (series.length === 0) return true;
  if (typeof series[0].t !== "number" || !Number.isFinite(series[0].t)) return false;
  for (let i = 1; i < series.length; i++) {
    const ti = series[i].t;
    if (typeof ti !== "number" || !Number.isFinite(ti) || ti < series[i - 1].t) return false;
  }
  return true;
}

export function chronological(series: HistorySeriesPoint[]): HistorySeriesPoint[] {
  if (isSortedFiniteByT(series)) return series;
  return series
    .filter((p) => typeof p.t === "number" && Number.isFinite(p.t))
    .sort((a, b) => a.t - b.t);
}

export function sortFinitePoints<T extends { t: number }>(points: T[]): T[] {
  if (isSortedFiniteByT(points)) return points;
  return points
    .filter((p) => typeof p.t === "number" && Number.isFinite(p.t))
    .sort((a, b) => a.t - b.t);
}

/** First index with `arr[i].t > targetT` (binary search on non-decreasing `t`). */
export function upperBoundT<T extends { t: number }>(arr: T[], targetT: number): number {
  let lo = 0;
  let hi = arr.length;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if (arr[mid].t <= targetT) lo = mid + 1;
    else hi = mid;
  }
  return lo;
}

/** First index with `arr[i].t >= targetT` (binary search on non-decreasing `t`). */
export function lowerBoundT<T extends { t: number }>(arr: T[], targetT: number): number {
  let lo = 0;
  let hi = arr.length;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if (arr[mid].t < targetT) lo = mid + 1;
    else hi = mid;
  }
  return lo;
}

function codexObservationTs(
  p: HistorySeriesPoint,
  prevAnchorT: number | null
): number | null {
  if (typeof p.codexAnchorTs === "number" && Number.isFinite(p.codexAnchorTs)) {
    return p.codexAnchorTs;
  }
  if (!p.kind || p.kind === "server_step") {
    return p.t;
  }
  return prevAnchorT;
}

/** Latest official Codex quota anchor timestamp represented in `series` at or before `maxT`. */
export function latestCodexAnchorTs(
  series: HistorySeriesPoint[],
  maxT: number,
  alreadyOrdered = false
): number | null {
  const ordered = alreadyOrdered ? series : chronological(series);
  const endIdx = upperBoundT(ordered, maxT);
  let latest: number | null = null;
  let earliestNeededT = -Infinity;
  for (let i = endIdx - 1; i >= 0; i--) {
    const p = ordered[i];
    if (latest !== null && p.t < earliestNeededT) break;
    const hasSmooth = typeof p.codexSmoothPct === "number" && Number.isFinite(p.codexSmoothPct);
    const hasServer = typeof p.codexServerPct === "number" && Number.isFinite(p.codexServerPct);
    if (!hasSmooth && !hasServer) continue;
    const obs =
      typeof p.codexAnchorTs === "number" && Number.isFinite(p.codexAnchorTs)
        ? p.codexAnchorTs
        : !p.kind || p.kind === "server_step"
          ? p.t
          : null;
    if (obs !== null && (latest === null || obs > latest)) {
      latest = obs;
      // Only points within skew window (~2s, generously padded to 10s) of `latest` can carry a larger `codexAnchorTs`.
      earliestNeededT = latest - 10;
    }
  }
  return latest;
}

/** Latest confirmed Codex credits observation timestamp represented in `series` at or before `maxT`. */
export function latestCodexCreditsTs(
  series: HistorySeriesPoint[],
  maxT: number,
  alreadyOrdered = false
): number | null {
  const ordered = alreadyOrdered ? series : chronological(series);
  const endIdx = upperBoundT(ordered, maxT);
  let latest: number | null = null;
  let earliestNeededT = -Infinity;
  for (let i = endIdx - 1; i >= 0; i--) {
    const p = ordered[i];
    if (latest !== null && p.t < earliestNeededT) break;
    if (typeof p.codexCredits !== "number" || !Number.isFinite(p.codexCredits) || p.codexCredits < 0) {
      continue;
    }
    const obs =
      typeof p.codexCreditsTs === "number" && Number.isFinite(p.codexCreditsTs)
        ? p.codexCreditsTs
        : p.t;
    if (latest === null || obs > latest) {
      latest = obs;
      earliestNeededT = latest - 10;
    }
  }
  return latest;
}

export function buildContinuousCodexSeries(
  series: HistorySeriesPoint[],
  alreadyOrdered = false
): Point[] {
  const points: Point[] = [];
  for (const { t, kind, codexSmoothPct: v } of alreadyOrdered ? series : chronological(series)) {
    if (typeof v !== "number" || !Number.isFinite(v)) continue;
    const prev = points.at(-1);
    if (kind === "server_step" && prev && Math.abs(v - prev.v) > 0.05) {
      // The time of the unobserved change is unknown. Hold until confirmation.
      points.push({ t, v: prev.v });
    }
    points.push({ t, v });
  }
  return points;
}

export function buildCodexStepPoints(
  series: HistorySeriesPoint[],
  from: number,
  to: number,
  nowUnix: number,
  serverRemInt?: number | null,
  lastAnchorTs?: number | null,
  liveFreshOverride?: boolean,
  alreadyOrdered = false
): Point[] {
  const end = Math.min(to, nowUnix);
  const points: Point[] = [];
  if (from > end) return points;

  const ordered = alreadyOrdered ? series : chronological(series);
  const endIdx = upperBoundT(ordered, end);
  // First index strictly greater than `from`
  const afterFromIdx = upperBoundT(ordered, from);

  // Carry the most recent official value across the left edge of the viewport,
  // while tracking the actual Codex observation timestamp (never an unrelated AGY/debit tick).
  let lastAnchorT: number | null = null;
  for (let i = afterFromIdx - 1; i >= 0; i--) {
    const p = ordered[i];
    const v = p.codexServerPct;
    if (typeof v !== "number" || !Number.isFinite(v)) continue;
    points[0] = { t: from, v };
    if (liveFreshOverride === undefined) {
      // Find the latest observation timestamp at or before `from`: keep scanning back past 10s
      // when legacy payloads lack `codexAnchorTs` until an actual official observation is found.
      let earliestNeeded = -Infinity;
      for (let j = i; j >= 0; j--) {
        const q = ordered[j];
        if (lastAnchorT !== null && q.t < earliestNeeded) break;
        if (typeof q.codexServerPct !== "number" || !Number.isFinite(q.codexServerPct)) continue;
        const obs =
          typeof q.codexAnchorTs === "number" && Number.isFinite(q.codexAnchorTs)
            ? q.codexAnchorTs
            : !q.kind || q.kind === "server_step"
              ? q.t
              : null;
        if (obs !== null && (lastAnchorT === null || obs > lastAnchorT)) {
          lastAnchorT = obs;
          earliestNeeded = lastAnchorT - 10;
        }
      }
    }
    break;
  }

  for (let i = afterFromIdx; i < endIdx; i++) {
    const p = ordered[i];
    const { t, codexServerPct: v } = p;
    if (typeof v !== "number" || !Number.isFinite(v)) continue;
    if (liveFreshOverride === undefined) {
      const obs = codexObservationTs(p, lastAnchorT);
      if (obs !== null && (lastAnchorT === null || obs > lastAnchorT)) {
        lastAnchorT = obs;
      }
    }
    if (v !== points.at(-1)?.v) {
      points.push({ t, v });
    }
  }
  const last = points.at(-1);
  const fresh =
    liveFreshOverride !== undefined
      ? liveFreshOverride
      : lastAnchorT == null ||
        lastAnchorTs == null ||
        !Number.isFinite(lastAnchorTs) ||
        toDeciseconds(lastAnchorTs) >= toDeciseconds(lastAnchorT);
  const live = end === nowUnix && fresh && Number.isFinite(serverRemInt) ? serverRemInt : null;
  const v = live ?? last?.v;
  if (v != null && (last?.t !== end || last.v !== v)) {
    points.push({ t: end, v });
  }
  return points;
}

export function buildCodexCreditsSeries(
  series: HistorySeriesPoint[],
  alreadyOrdered = false
): Point[] {
  const points: Point[] = [];
  for (const { t, codexCredits: v } of alreadyOrdered ? series : chronological(series)) {
    if (typeof v !== "number" || !Number.isFinite(v) || v < 0) continue;
    const prev = points.at(-1);
    if (prev && prev.t === t) {
      prev.v = v;
    } else {
      points.push({ t, v });
    }
  }
  return points;
}

export function shouldAutoUseCreditsAxis(
  windowPctPts: Point[],
  windowCreditsPts: Point[],
  creditsMode?: boolean,
  liveCredits?: number | null,
  includesLiveNow = true
): boolean {
  if (includesLiveNow) {
    if (creditsMode === true) {
      return (
        windowCreditsPts.length > 0 ||
        (liveCredits !== null && liveCredits !== undefined && Number.isFinite(liveCredits) && liveCredits >= 0)
      );
    }
    if (creditsMode === false) {
      return false;
    }
  }
  if (windowCreditsPts.length === 0 || windowPctPts.length === 0) return false;
  if (!windowPctPts.every((p) => isCodexRemExhausted(p.v))) return false;
  return windowCreditsPts.some((p) => p.v > 0);
}

export function isQuotaReset(dv: number): boolean {
  return Math.round(dv * 10_000) >= 50_000;
}

export function isCodexRollover(prev: number, cur: number, codex = false): boolean {
  return isQuotaReset(cur - prev) || (codex && cur >= 99.5 && cur > prev + 1.5);
}

export function isSeriesBreak(
  dt: number,
  dv: number,
  codex: boolean,
  curV?: number
): boolean {
  // Both the horizontal hold and the vertical correction must survive gap filtering.
  if (codex && (dt === 0 || dv === 0)) return false;
  if (codex && curV !== undefined && curV >= 99.5 && dv > 1.5) return true;
  return isQuotaReset(dv) || dt > 4500 || (dt < 120 && dv < -4);
}

export function isCreditsSeriesBreak(dt: number, dv: number): boolean {
  // Break on long offline gaps (>75m) or confirmed credit top-ups (>= +50.00cr, exact hundredths).
  return dt > 4500 || Math.round(dv * 100) >= 5000;
}
