import type { QuotaPoolData } from "./types";

export const CREDITS_PALETTE = {
  bgBase: "#2C2214",
  bgFill: "#7A5218",
  edgeColor: "#F59E0B",
  accent: "#F59E0B",
} as const;

export function isCodexRemExhausted(remPct: number | null | undefined): boolean {
  if (remPct === null || remPct === undefined || !Number.isFinite(remPct)) return false;
  const remUbp = Math.round(Math.max(0, remPct) * 100_000);
  return Math.floor((remUbp + 5) / 10) <= 50;
}

export function isPoolCreditsMode(pool: QuotaPoolData): boolean {
  if (typeof pool.creditsMode === "boolean") return pool.creditsMode;
  return (
    pool.id === "codex-gpt" &&
    isCodexRemExhausted(pool.remPct) &&
    pool.credits !== null &&
    pool.credits !== undefined &&
    Number.isFinite(pool.credits) &&
    pool.credits > 0
  );
}

export function fmtCreditsHeroNumber(v: number | null | undefined): string {
  if (v === null || v === undefined || !Number.isFinite(v)) return "--";
  const clamped = Math.max(0, v);
  if (clamped >= 100) return `${Math.round(clamped)}`;
  if (clamped >= 10) return (Math.round(clamped * 10) / 10).toFixed(1);
  return (Math.round(clamped * 100) / 100).toFixed(2);
}

export function fmtCreditsHero(v: number | null | undefined): string {
  return `${fmtCreditsHeroNumber(v)}cr`;
}

export function fmtCreditsNumber(v: number | null | undefined): string {
  if (v === null || v === undefined || !Number.isFinite(v)) return "--";
  const clamped = Math.max(0, v);
  if (clamped >= 1000) return clamped.toFixed(1);
  if (clamped >= 100) return clamped.toFixed(1);
  return clamped.toFixed(2);
}

export function fmtCreditsAxis(v: number, span?: number): string {
  if (!Number.isFinite(v)) return "--";
  const clamped = Math.max(0, v);
  if (span !== undefined && Number.isFinite(span) && span < 5) {
    return `${clamped.toFixed(1)}cr`;
  }
  if (clamped >= 10000 && (span === undefined || span >= 500)) {
    return `${(clamped / 1000).toFixed(1)}k`;
  }
  if (clamped >= 100) return `${Math.round(clamped)}cr`;
  return `${clamped.toFixed(1)}cr`;
}

export function fmtCreditsRate(
  v: number | null | undefined,
  withPerHour = true
): string {
  const suffix = withPerHour ? "cr/h" : "cr";
  if (v === null || v === undefined || !Number.isFinite(v) || v < 0.05) {
    return `0${suffix}`;
  }
  if (v >= 10000) {
    return `-${(Math.round(v / 100) / 10).toFixed(1)}k${suffix}`;
  }
  if (v >= 10) return `-${Math.round(v)}${suffix}`;
  return `-${(Math.round(v * 10) / 10).toFixed(1)}${suffix}`;
}

export function fmtCreditsRateCompact(v: number | null | undefined): string {
  return fmtCreditsRate(v, false);
}

export function fmtCreditsRateSummary(v: number | null | undefined): string {
  if (v === null || v === undefined || !Number.isFinite(v) || v < 0.05) {
    return "0cr/h";
  }
  if (v >= 10000) return `${(Math.round(v / 100) / 10).toFixed(1)}kcr/h`;
  if (v >= 10) return `${Math.round(v)}cr/h`;
  return `${(Math.round(v * 10) / 10).toFixed(1)}cr/h`;
}

export function creditsBarFillPct(credits: number | null | undefined): number {
  if (credits === null || credits === undefined || !Number.isFinite(credits) || credits <= 0) {
    return 0;
  }
  return Math.min(100, Math.max(12, Math.round((Math.log10(credits + 1) / Math.log10(5001)) * 100)));
}
