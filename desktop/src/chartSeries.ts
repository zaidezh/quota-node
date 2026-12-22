import type { HistorySeriesPoint } from "./types";

type Point = { t: number; v: number };

function chronological(series: HistorySeriesPoint[]) {
  return [...series].sort((a, b) => a.t - b.t);
}

export function buildContinuousCodexSeries(series: HistorySeriesPoint[]): Point[] {
  const points: Point[] = [];
  for (const { t, kind, codexSmoothPct: v } of chronological(series)) {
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
  lastAnchorTs?: number | null
): Point[] {
  const end = Math.min(to, nowUnix);
  const points: Point[] = [];
  if (from > end) return points;

  // Carry the most recent official value across the left edge of the viewport.
  for (const { t, codexServerPct: v } of chronological(series)) {
    if (t > end) break;
    if (typeof v !== "number" || !Number.isFinite(v)) continue;
    if (t <= from) {
      points[0] = { t: from, v };
    } else if (v !== points.at(-1)?.v) {
      points.push({ t, v });
    }
  }
  const last = points.at(-1);
  const fresh = !last || lastAnchorTs == null || lastAnchorTs >= last.t;
  const live = end === nowUnix && fresh && Number.isFinite(serverRemInt) ? serverRemInt : null;
  const v = live ?? last?.v;
  if (v != null && (last?.t !== end || last.v !== v)) {
    points.push({ t: end, v });
  }
  return points;
}

export function isQuotaReset(dv: number): boolean {
  return Math.round(dv * 10_000) >= 50_000;
}

export function isSeriesBreak(dt: number, dv: number, codex: boolean): boolean {
  // Both the horizontal hold and the vertical correction must survive gap filtering.
  if (codex && (dt === 0 || dv === 0)) return false;
  return isQuotaReset(dv) || dt > 4500 || (dt < 120 && dv < -4);
}
