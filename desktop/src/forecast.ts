import type { QuotaPoolData } from "./types";

export function windowLabel(s: number) {
  return s % 3600 === 0 ? s / 3600 + "h" : s % 60 === 0 ? s / 60 + "m" : s + "s";
}

export function predictions(p: QuotaPoolData | undefined, cr: boolean) {
  const [windowRate, windowEta, windowPace, trendRate, trendEta, old, eta, pace, six, one, balance] = cr
    ? [p?.creditsRateWindow, p?.creditsEtaWindowHours, p?.creditsPaceWindowRatio,
       p?.creditsRateTrend, p?.creditsEtaTrendHours, p?.creditsRateSustained,
       p?.creditsEtaHours, p?.creditsPaceRatio, p?.creditsRate6h, p?.creditsRate1h, p?.credits]
    : [p?.rateWindow, p?.etaWindowHours, p?.paceWindowRatio,
       p?.rateTrend, p?.etaTrendHours, p?.rateSustained,
       p?.etaExhaustHours, p?.paceRatio, p?.rate6h, p?.rate1h, p?.remPct];
  const valid = (r?: number | null) => r != null && Number.isFinite(r) && r >= 0 ? r : null;
  const fallback = eta && eta > 0 && balance != null ? balance / eta : six ?? one;
  const rate = valid(windowRate !== undefined ? windowRate : old !== undefined ? old : fallback);
  const trend = valid(trendRate === undefined ? six ?? one : trendRate);
  const reference = trendRate !== undefined ? null : six != null ? "6h" : one != null ? "1h" : null;
  const low = (x?: string | number) => x === "low" || (typeof x === "number" && x < 0.5);
  const meta = p?.forecast?.unit === (cr ? "credits_per_hour" : "pct_per_hour") ? p.forecast : null;
  return {
    rate, trend, reference,
    eta: rate === 0 || windowRate === null ? null : windowEta !== undefined ? windowEta : eta ?? undefined,
    trendEta: trendEta,
    ratio: windowRate === null ? null : windowPace !== undefined ? windowPace : rate === 0 ? 0 : pace,
    low: low(meta?.window?.confidence), trendLow: low(meta?.trend?.confidence),
  };
}

export type Predictions = ReturnType<typeof predictions>;
