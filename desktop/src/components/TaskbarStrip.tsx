import { poolIndicator, radarPool, radarSummary, visualStyle } from "../telemetryState";
import React, { useEffect, useRef, useState } from "react";
import { ChevronUp } from "lucide-react";
import type {
  AccountCardData,
  QuotaPoolData,
  TaskbarVisualTier,
  TelemetrySnapshot,
  UserConfig,
} from "../types";
import { useI18n, type I18nDict } from "../i18n";
import { mergeModelCounts, resolveModelAlias } from "../modelAliases";
import { resolveEffectiveTier } from "../taskbarLayout";
import {
  CREDITS_PALETTE,
  creditsBarFillPct,
  fmtCreditsHero,
  fmtCreditsRate,
  fmtCreditsRateCompact,
  isPoolCreditsMode,
} from "../creditsFormat";

interface TaskbarStripProps {
  snapshot: TelemetrySnapshot;
  config: UserConfig;
  flyoutOpen: boolean;
  onToggleFlyout: () => void;
}

function fmtPct2(v: number | null | undefined): string {
  if (v === null || v === undefined || !Number.isFinite(v)) return "--.--%";
  return `${v.toFixed(2)}%`;
}

function fmtRate(v: number | null | undefined): string {
  if (v === null || v === undefined || !Number.isFinite(v)) return "0.00/h";
  if (v < 0.005) return "0.00/h";
  if (v >= 100) return `-${v.toFixed(0)}/h`;
  if (v >= 10) return `-${v.toFixed(1)}/h`;
  return `-${v.toFixed(2)}/h`;
}

function fmtCompactRateNum(v: number): string {
  if (v < 0.005) return "0.00";
  if (v >= 100) return `-${v.toFixed(0)}`;
  if (v >= 10) return `-${v.toFixed(1)}`;
  return `-${v.toFixed(2)}`;
}

function fmtRemoteRate(v: number | null | undefined): string {
  if (v === null || v === undefined || !Number.isFinite(v) || v < 0.005) return "";
  if (v >= 100) return `☁-${v.toFixed(0)}`;
  if (v >= 10) return `☁-${v.toFixed(1)}`;
  return `☁-${v.toFixed(2)}`;
}

function fmtResetCompact(hours: number | null | undefined): string {
  if (hours === null || hours === undefined || !Number.isFinite(hours) || hours <= 0) {
    return "—";
  }
  const d = Math.floor(hours / 24);
  const h = Math.floor(hours % 24);
  if (d > 0) return `${d}d${h}h`;
  if (h >= 1) return `${h}h`;
  return `${Math.max(1, Math.round(hours * 60))}m`;
}

function rateColorClass(rateLive: number | null | undefined, pace: number | null | undefined): string {
  if (rateLive !== null && rateLive !== undefined && rateLive >= 0.005) {
    if (pace !== null && pace !== undefined && pace >= 1.55) return "text-rose-300";
    if (pace !== null && pace !== undefined && pace >= 1.15) return "text-amber-200";
    return "text-cyan-200";
  }
  return "text-[#9AA7BF]";
}

/**
 * Feathered left -> right liquid fill inside a rounded frosted glass sub-chamber:
 * Smoothly feathers the right boundary with a soft gradient + subtle ambient glow.
 */
const FeatheredLiquidLayer: React.FC<{ pool: QuotaPoolData }> = ({ pool }) => {
  const creditsMode = isPoolCreditsMode(pool);
  const bgBase = creditsMode ? CREDITS_PALETTE.bgBase : pool.bgBase;
  const bgFill = creditsMode ? CREDITS_PALETTE.bgFill : pool.bgFill;
  const edgeColor = creditsMode ? CREDITS_PALETTE.edgeColor : pool.edgeColor;
  const pct = creditsMode
    ? (pool.credits ?? 0) > 0
      ? 100
      : 0
    : pool.remPct !== null && pool.remPct !== undefined
      ? Math.max(0, Math.min(100, pool.remPct))
      : 0;

  return (
    <div
      className="relative w-full h-full rounded-[4px] overflow-hidden"
      style={{
        backgroundColor: `${bgBase}CC`,
        boxShadow: "inset 0 1px 2px rgba(0,0,0,0.22)",
      }}
    >
      <div
        className="absolute inset-y-0 left-0 transition-[width] duration-150 ease-out"
        style={{
          width: `${Math.min(100, pct + 4)}%`,
          background:
            pct >= 98
              ? creditsMode
                ? `linear-gradient(90deg, ${bgFill}D8 0%, ${bgFill}A8 75%, ${edgeColor}55 100%)`
                : `linear-gradient(90deg, ${bgFill} 0%, ${bgFill} 100%)`
              : `linear-gradient(90deg, ${bgFill} 0%, ${bgFill} calc(100% - 22px), ${edgeColor}44 calc(100% - 8px), transparent 100%)`,
        }}
      />
      {pct > 2 && pct < 98 && (
        <div
          className="absolute inset-y-0 w-[26px] pointer-events-none transition-[left] duration-150 ease-out"
          style={{
            left: `calc(${pct}% - 13px)`,
            background: `radial-gradient(ellipse at center, ${edgeColor}4A 0%, transparent 72%)`,
          }}
        />
      )}
      <div
        className="absolute inset-0 pointer-events-none"
        style={{
          background:
            "linear-gradient(180deg, rgba(255,255,255,0.11) 0%, rgba(255,255,255,0.02) 45%, rgba(0,0,0,0.10) 100%)",
          boxShadow: "inset 0 1px 0 rgba(255,255,255,0.14)",
        }}
      />
    </div>
  );
};

function shortPoolTitle(displayTitle: string): string {
  const trimmed = displayTitle.trim();
  const lower = trimmed.toLowerCase();
  if (lower === "openai pro" || lower === "openai") return "GPT";
  if (lower === "google ultra" || lower === "google") return "Gemini";
  if (lower === "claude") return "Claude";
  const first = trimmed.split(/\s+/)[0] || trimmed;
  return first.length > 7 ? first.slice(0, 7) : first;
}

function shortMiniTag(displayTitle: string): string {
  const trimmed = displayTitle.trim();
  const lower = trimmed.toLowerCase();
  if (lower === "openai pro" || lower === "openai") return "G";
  if (lower === "google ultra" || lower === "google") return "M";
  if (lower === "claude") return "C";
  const first = trimmed.split(/\s+/)[0] || trimmed;
  const chars = Array.from(first);
  return chars.slice(0, 2).join("");
}

function fmtPct1(v: number | null | undefined): string {
  if (v === null || v === undefined || !Number.isFinite(v)) return "--.-%";
  return `${v.toFixed(1)}%`;
}

function fmtPct0(v: number | null | undefined): string {
  if (v === null || v === undefined || !Number.isFinite(v)) return "--%";
  return `${Math.round(v)}%`;
}

const RadarContext = React.createContext<TelemetrySnapshot["resetRadar"]>(undefined);

function PoolBadge({ pool }: { pool: QuotaPoolData }) {
  const mark = poolIndicator(React.useContext(RadarContext), pool.id);
  if (!mark) return null;
  return (
    <span className={`radar-frame absolute inset-0 z-[15] pointer-events-none rounded-[inherit] border ${
      mark === "⚡" ? "border-amber-300 text-amber-200" :
      mark === "✓" ? "border-emerald-300 text-emerald-200" : "border-cyan-300 text-cyan-200"
    }`}>
      <span className="absolute -left-px -top-px rounded-sm bg-slate-950 text-[9px] font-bold leading-[10px]">{mark}</span>
    </span>
  );
}

interface FlatPoolEntry {
  key: string;
  displayTitle: string;
  pool: QuotaPoolData;
}

function flattenPools(accounts: AccountCardData[]): FlatPoolEntry[] {
  const out: FlatPoolEntry[] = [];
  for (const acc of accounts) {
    acc.pools.forEach((pool, idx) => {
      out.push({
        key: `${acc.id}:${pool.id}`,
        displayTitle: idx === 0 ? acc.name : pool.label || "Claude",
        pool,
      });
    });
  }
  return out;
}

const StackedBarsCard: React.FC<{
  pools: FlatPoolEntry[];
  showRate: boolean;
}> = ({ pools, showRate }) => {
  return (
    <div
      className="relative flex-1 min-w-0 h-full overflow-hidden rounded-[7px] border border-[#BFD4FA]/[0.20] p-[3px] flex flex-col gap-[2px]"
      style={{
        background:
          "linear-gradient(180deg, rgba(48, 62, 88, 0.90) 0%, rgba(34, 44, 66, 0.92) 55%, rgba(26, 35, 54, 0.94) 100%)",
        boxShadow:
          "inset 0 1px 0 rgba(226, 238, 255, 0.22), inset 0 -1px 0 rgba(0, 0, 0, 0.28)",
      }}
    >
      {pools.map(({ key, displayTitle, pool }) => {
        const creditsMode = isPoolCreditsMode(pool);
        const rateVal = creditsMode ? (pool.creditsRateLive ?? 0) : (pool.rateLive ?? 0);
        const rateThreshold = creditsMode ? 0.05 : 0.005;
        const paceVal = creditsMode ? pool.creditsPaceRatio : pool.paceRatio;
        const remoteVal = creditsMode ? 0 : (pool.rateRemote ?? 0);
        const totalCnt = (pool.activeCount ?? 0) + (pool.peerActiveCount ?? 0);
        const isPending =
          rateVal < rateThreshold && Boolean(pool.inFlight || (creditsMode && pool.peerInFlight));
        const showRemote = !creditsMode && (remoteVal >= 0.005 || Boolean(pool.peerInFlight));
        const title = shortPoolTitle(displayTitle);
        const accent = creditsMode ? CREDITS_PALETTE.accent : pool.accent;

        return (
          <div
            key={key}
            className="relative flex-1 min-h-0 rounded-[3px] overflow-hidden"
          >
            <PoolBadge pool={pool} />
            <div className="absolute inset-0 pointer-events-none">
              <FeatheredLiquidLayer pool={pool} />
            </div>
            <div
              className="absolute inset-y-0 left-0 w-[2.5px] pointer-events-none"
              style={{ backgroundColor: accent }}
            />
            <div className="relative z-10 h-full px-[6px] flex items-center justify-between gap-1 leading-none">
              <span className="inline-flex items-center gap-[3px] min-w-0 truncate text-[9.5px] font-semibold text-[#E8F0FE] text-crisp">
                {totalCnt > 0 && (
                  <span className="w-[4px] h-[4px] rounded-full bg-emerald-400 animate-live-dot shrink-0" />
                )}
                <span className="truncate">{title}</span>
              </span>
              <span className="inline-flex items-baseline gap-1 shrink-0 tabular-nums leading-none">
                <span className={`text-[10px] font-bold text-crisp ${creditsMode ? "text-amber-200" : "text-white"}`}>
                  {creditsMode ? fmtCreditsHero(pool.credits) : fmtPct1(pool.remPct)}
                </span>
                {showRate &&
                  (isPending ? (
                    <span className="text-[9px] font-bold text-cyan-300 animate-live-dot">
                      ···
                    </span>
                  ) : rateVal >= rateThreshold ? (
                    <span
                      className={`text-[9px] font-semibold text-crisp ${
                        creditsMode
                          ? rateColorClass(1, paceVal)
                          : rateColorClass(rateVal, paceVal)
                      }`}
                    >
                      {creditsMode ? fmtCreditsRateCompact(rateVal) : `-${rateVal.toFixed(1)}`}
                    </span>
                  ) : showRemote ? (
                    <span className="text-[9px] font-semibold text-violet-300 text-crisp">
                      {remoteVal >= 0.005 ? `☁-${remoteVal.toFixed(1)}` : "☁···"}
                    </span>
                  ) : (
                    <span className="text-[9px] font-medium text-[#B4C2D8] text-crisp">
                      {fmtResetCompact(pool.hoursUntilReset)}
                    </span>
                  ))}
              </span>
            </div>
          </div>
        );
      })}
    </div>
  );
};

const MiniSlimBarsCard: React.FC<{
  pools: FlatPoolEntry[];
  showTag: boolean;
}> = ({ pools, showTag }) => {
  return (
    <div
      className="relative flex-1 min-w-0 h-full overflow-hidden rounded-[6px] border border-[#BFD4FA]/[0.20] p-[2px] flex flex-col gap-[1.5px]"
      style={{
        background:
          "linear-gradient(180deg, rgba(48, 62, 88, 0.90) 0%, rgba(34, 44, 66, 0.92) 55%, rgba(26, 35, 54, 0.94) 100%)",
        boxShadow:
          "inset 0 1px 0 rgba(226, 238, 255, 0.22), inset 0 -1px 0 rgba(0, 0, 0, 0.28)",
      }}
    >
      {pools.map(({ key, displayTitle, pool }) => {
        const creditsMode = isPoolCreditsMode(pool);
        const totalCnt = (pool.activeCount ?? 0) + (pool.peerActiveCount ?? 0);
        const accent = creditsMode ? CREDITS_PALETTE.accent : pool.accent;
        return (
          <div
            key={key}
            className="relative flex-1 min-h-0 rounded-[2.5px] overflow-hidden"
          >
            <PoolBadge pool={pool} />
            <div className="absolute inset-0 pointer-events-none">
              <FeatheredLiquidLayer pool={pool} />
            </div>
            <div
              className="absolute inset-y-0 left-0 w-[2.5px] pointer-events-none"
              style={{ backgroundColor: accent }}
            />
            <div className="relative z-10 h-full px-[4px] flex items-center justify-between gap-[2px] leading-none">
              <span className="inline-flex items-center gap-[2px] min-w-0 truncate">
                {totalCnt > 0 && (
                  <span className="w-[3.5px] h-[3.5px] rounded-full bg-emerald-400 animate-live-dot shrink-0" />
                )}
                {showTag && (
                  <span className="text-[8.5px] font-semibold text-[#D6E2F6] truncate text-crisp">
                    {shortMiniTag(displayTitle)}
                  </span>
                )}
              </span>
              <span className={`text-[9.5px] font-bold tabular-nums leading-none text-crisp shrink-0 ${creditsMode ? "text-amber-200" : "text-white"}`}>
                {creditsMode ? fmtCreditsHero(pool.credits) : fmtPct0(pool.remPct)}
              </span>
            </div>
          </div>
        );
      })}
    </div>
  );
};

const MiniIconButton: React.FC<{
  pools: FlatPoolEntry[];
  totalFlights: number;
  onlinePeers: number;
  flyoutOpen: boolean;
  hasData: boolean;
}> = ({ pools, totalFlights, onlinePeers, flyoutOpen, hasData }) => {
  return (
    <div
      className={`w-full h-full rounded-[7px] px-[5px] py-[4px] flex flex-col justify-between border transition-colors ${
        flyoutOpen
          ? "border-[#60A5FA]/70"
          : "border-[#BFD4FA]/[0.24] hover:border-[#BFD4FA]/[0.40]"
      }`}
      style={{
        background: flyoutOpen
          ? "linear-gradient(180deg, rgba(45, 68, 108, 0.94) 0%, rgba(30, 46, 78, 0.95) 100%)"
          : "linear-gradient(180deg, rgba(48, 62, 88, 0.92) 0%, rgba(34, 44, 66, 0.94) 55%, rgba(26, 35, 54, 0.96) 100%)",
        boxShadow:
          "inset 0 1px 0 rgba(226, 238, 255, 0.22), inset 0 -1px 0 rgba(0, 0, 0, 0.28)",
      }}
    >
      {!hasData ? (
        <div className="flex-1 flex items-center justify-center">
          <span className="w-2 h-2 rounded-full bg-amber-400 animate-live-dot" />
        </div>
      ) : (
        <div className="flex-1 min-h-0 flex flex-col justify-center gap-[3px]">
          {pools.slice(0, 3).map(({ key, pool }) => {
            const creditsMode = isPoolCreditsMode(pool);
            const pct = creditsMode
              ? creditsBarFillPct(pool.credits)
              : pool.remPct !== null && pool.remPct !== undefined
                ? Math.max(0, Math.min(100, pool.remPct))
                : 0;
            const barStart = creditsMode ? CREDITS_PALETTE.accent : pool.accent;
            const barEnd = creditsMode ? "#FDE68A" : pool.edgeColor;
            return (
              <div
                key={key}
                className="icon-meter relative w-full h-[4px] rounded-full bg-black/45"
              >
                <PoolBadge pool={pool} />
                <div
                  className="h-full rounded-full transition-[width] duration-150"
                  style={{
                    width: `${Math.max(pct > 0 ? 8 : 0, pct)}%`,
                    background: `linear-gradient(90deg, ${barStart} 0%, ${barEnd} 100%)`,
                  }}
                />
              </div>
            );
          })}
        </div>
      )}

      <div className="flex items-center justify-between gap-[2px] leading-none pt-[2px]">
        <span className="inline-flex items-center gap-[2px] leading-none">
          <span
            className={`text-[9.5px] font-bold tabular-nums leading-none text-crisp ${
              totalFlights > 0 ? "text-emerald-400" : "text-[#9AA7BF]"
            }`}
          >
            {totalFlights}
          </span>
          {onlinePeers > 0 && (
            <span className="w-[3.5px] h-[3.5px] rounded-full bg-violet-400 shrink-0" />
          )}
        </span>
        <ChevronUp
          className={`w-2.5 h-2.5 leading-none transition-transform duration-150 ${
            flyoutOpen ? "rotate-180 text-[#60A5FA]" : "text-[#9CA6BC]"
          }`}
        />
      </div>
    </div>
  );
};

/**
 * 2-Row Ultra-Compact Pool Cell (compact mode — saves ~34% taskbar width, zero title truncation!):
 * - Row 1: Crisp short pool name (GPT / Gemini / Claude) + live dot if active + reset countdown
 * - Row 2 (Hero): Bold 2-decimal quota % + live rate (or remote rate)
 */
const PoolCompactTwoRowCell: React.FC<{
  displayTitle: string;
  pool: QuotaPoolData;
}> = ({ displayTitle, pool }) => {
  const creditsMode = isPoolCreditsMode(pool);
  const rateVal = creditsMode ? (pool.creditsRateLive ?? 0) : (pool.rateLive ?? 0);
  const rateThreshold = creditsMode ? 0.05 : 0.005;
  const paceVal = creditsMode ? pool.creditsPaceRatio : pool.paceRatio;
  const remoteVal = creditsMode ? 0 : (pool.rateRemote ?? 0);
  const isPendingCheckout =
    rateVal < rateThreshold && Boolean(pool.inFlight || (creditsMode && pool.peerInFlight));
  const totalCnt = (pool.activeCount ?? 0) + (pool.peerActiveCount ?? 0);
  const title = shortPoolTitle(displayTitle);
  const showRemote = !creditsMode && (remoteVal >= 0.005 || Boolean(pool.peerInFlight));

  return (
    <div className="relative rounded-[6px] flex-1 min-w-0 h-full flex flex-col justify-center gap-[3px] px-[5px] py-[4px] leading-none">
      <PoolBadge pool={pool} />
      {/* Row 1: Short Name + Live Dot + Reset */}
      <div className="flex items-center justify-between gap-1 min-w-0">
        <span className="inline-flex items-center gap-[3px] text-[10px] leading-[1.15] font-semibold text-[#E6EEFC] truncate text-crisp">
          {totalCnt > 0 && (
            <span className="w-[4.5px] h-[4.5px] rounded-full bg-emerald-400 animate-live-dot shrink-0" />
          )}
          <span className="truncate">{title}</span>
        </span>
        <span className="text-[9.5px] leading-[1.15] font-medium tabular-nums text-[#B4C2D8] shrink-0 text-crisp">
          {fmtResetCompact(pool.hoursUntilReset)}
        </span>
      </div>

      {/* Row 2: Hero Quota % (or Credits) + Compact Rate */}
      <div className="flex items-baseline justify-between gap-1 min-w-0 overflow-hidden">
        <span className={`text-[12.5px] font-bold tabular-nums tracking-tight leading-none text-crisp shrink-0 ${creditsMode ? "text-amber-200" : "text-white"}`}>
          {creditsMode ? fmtCreditsHero(pool.credits) : fmtPct2(pool.remPct)}
        </span>
        {isPendingCheckout ? (
          <span className="text-[10.5px] font-bold tracking-widest leading-none text-cyan-300 animate-live-dot text-crisp shrink-0">
            ···
          </span>
        ) : showRemote && rateVal < 0.005 ? (
          <span className="text-[10px] font-semibold tabular-nums leading-none text-violet-300 truncate text-crisp">
            {remoteVal >= 0.005 ? `☁-${remoteVal.toFixed(1)}` : "☁···"}
          </span>
        ) : (
          <span
            className={`text-[10.5px] font-semibold tabular-nums tracking-tight leading-none text-crisp truncate ${
              creditsMode
                ? rateVal >= rateThreshold
                  ? rateColorClass(1, paceVal)
                  : "text-[#9AA7BF]"
                : rateColorClass(rateVal, paceVal)
            }`}
          >
            {creditsMode
              ? fmtCreditsRateCompact(rateVal)
              : rateVal >= 0.005
                ? `-${rateVal.toFixed(2)}`
                : "0.00"}
          </span>
        )}
      </div>
    </div>
  );
};

/**
 * 3-Row Detailed Pool Cell (fills full 48px taskbar height with zero title clipping!):
 * - Row 1: Full account name ("OpenAI Pro" / "Google Ultra" / "Claude") + 1h calls (or urgent alert) + reset time
 * - Row 2: Quota % (2 decimals) + local 1s rate + cloud/peer rate (☁)
 * - Row 3: Active model(s) & thread count on left + 5h window badge / remote peer count on right
 */
const PoolThreeRowCell: React.FC<{
  displayTitle: string;
  pool: QuotaPoolData;
  modelAliases?: Record<string, string>;
  t: I18nDict;
}> = ({ displayTitle, pool, modelAliases, t }) => {
  const creditsMode = isPoolCreditsMode(pool);
  const rateVal = creditsMode ? (pool.creditsRateLive ?? 0) : (pool.rateLive ?? 0);
  const rateThreshold = creditsMode ? 0.05 : 0.005;
  const paceVal = creditsMode ? pool.creditsPaceRatio : pool.paceRatio;
  const remoteVal = creditsMode ? 0 : (pool.rateRemote ?? 0);
  const isPendingCheckout =
    rateVal < rateThreshold && Boolean(pool.inFlight || (creditsMode && pool.peerInFlight));
  const remoteStr = creditsMode ? "" : fmtRemoteRate(remoteVal);
  const localCnt = pool.activeCount ?? 0;
  const peerCnt = pool.peerActiveCount ?? 0;
  const totalCnt = localCnt + peerCnt;

  // Keep non-urgent "5h XX%" out of Row 1 so "Google Ultra" NEVER truncates to "Google U..."!
  const is5hTag = Boolean(pool.alertTag && pool.alertTag.startsWith("5h "));
  const urgentAlert = pool.alertTag && !is5hTag ? pool.alertTag : null;
  const has5hSubWindow =
    pool.window5hPct !== null && pool.window5hPct !== undefined && pool.window5hPct < 99.9;

  // Row 1 middle hint: urgent ETA exhaust alert takes priority, else 1h calls
  const row1Mid = urgentAlert ? (
    <span className="text-[10px] leading-[1.15] font-semibold text-amber-300 tabular-nums shrink-0 text-crisp">
      {urgentAlert}
    </span>
  ) : (pool.calls1h ?? 0) > 0 ? (
    <span className="text-[10px] leading-[1.15] font-medium text-[#A9B7CF] tabular-nums shrink-0 text-crisp">
      {pool.calls1h}
      {t.callsUnit}
    </span>
  ) : null;

  const right5hPill = has5hSubWindow ? (
    <span
      className={`text-[9.5px] leading-[1.15] font-semibold tabular-nums shrink-0 text-crisp ${
        (pool.window5hPct ?? 100) < 75 ? "text-amber-300" : "text-[#9AB0CE]"
      }`}
    >
      5h {Math.round(pool.window5hPct ?? 0)}%
    </span>
  ) : null;

  // Row 3: Active model(s) rendered as per-model green-dot badges (e.g. `●2 C  ●2 N`)
  let row3Left: React.ReactNode;
  if (totalCnt > 0) {
    const merged = mergeModelCounts(pool.activeModels ?? [], modelAliases);

    if (merged.length === 0) {
      const fallback = resolveModelAlias(pool.activeModel ?? "", pool.activeModel ?? "", modelAliases);
      row3Left = (
        <span className="inline-flex items-center gap-[3px] text-[10.5px] leading-[1.15] font-medium text-[#E5EEFC] tabular-nums truncate text-crisp">
          <span className="w-[5px] h-[5px] rounded-full bg-emerald-400 animate-live-dot shrink-0" />
          <span className="font-semibold text-emerald-300">{totalCnt}</span>
          {fallback && <span className="truncate text-[#C9D6EB]">{fallback}</span>}
        </span>
      );
    } else {
      const shown = merged.slice(0, 3);
      const extra = merged.length - shown.length;
      row3Left = (
        <span className="inline-flex items-center gap-[6px] text-[10.5px] leading-[1.15] font-medium text-[#E5EEFC] tabular-nums truncate text-crisp">
          {shown.map((item) => (
            <span key={item.label} className="inline-flex items-center gap-[2.5px] shrink-0">
              <span className="w-[5px] h-[5px] rounded-full bg-emerald-400 animate-live-dot shrink-0" />
              <span className="font-semibold text-emerald-300">{item.count}</span>
              <span className="text-[#C9D6EB]">{item.label}</span>
            </span>
          ))}
          {extra > 0 && <span className="text-[9.5px] text-[#9AB0CE] shrink-0">+{extra}</span>}
        </span>
      );
    }
  } else if (creditsMode) {
    row3Left = (
      <span className="text-[10px] leading-[1.15] font-medium text-amber-200/80 tabular-nums truncate text-crisp">
        {t.idle} · {t.weeklyExhausted}
      </span>
    );
  } else if (pool.credits !== null && pool.credits !== undefined) {
    row3Left = (
      <span className="text-[10px] leading-[1.15] font-medium text-[#98A8C2] tabular-nums truncate text-crisp">
        {t.idle} · {Math.round(pool.credits)}cr
      </span>
    );
  } else {
    row3Left = (
      <span className="text-[10px] leading-[1.15] font-medium text-[#8694AC] truncate text-crisp">
        {t.idle}
      </span>
    );
  }

  return (
    <div className="relative rounded-[6px] flex-1 min-w-0 h-full flex flex-col justify-between px-[6px] py-[2px] leading-none">
      <PoolBadge pool={pool} />
      {/* Row 1: Full Account Name + Calls/Urgent Alert + Reset Countdown */}
      <div className="flex items-center justify-between gap-1 min-w-0">
        <span className="text-[10.5px] leading-[1.18] font-semibold text-[#E6EEFC] truncate text-crisp">
          {displayTitle}
        </span>
        <div className="flex items-center gap-1 shrink-0">
          {row1Mid}
          <span className="text-[10px] leading-[1.15] font-medium tabular-nums text-[#B4C2D8] text-crisp">
            {fmtResetCompact(pool.hoursUntilReset)}
          </span>
        </div>
      </div>

      {/* Row 2 (Hero Row): Large 2-Decimal Quota % (or Credits) + Full-Size Local Rate + Cloud/Peer Rate */}
      <div className="flex items-baseline justify-between gap-1 min-w-0 overflow-hidden">
        <div className="flex items-baseline gap-[3px] min-w-0">
          <span className={`text-[13px] font-bold tabular-nums tracking-tight leading-none text-crisp shrink-0 ${creditsMode ? "text-amber-200" : "text-white"}`}>
            {creditsMode ? fmtCreditsHero(pool.credits) : fmtPct2(pool.remPct)}
          </span>
          {isPendingCheckout ? (
            <span className="text-[11.5px] font-bold tracking-widest leading-none text-cyan-300 animate-live-dot text-crisp shrink-0">
              ···
            </span>
          ) : (
            <span
              className={`text-[11.5px] font-semibold tabular-nums tracking-tight leading-none text-crisp truncate ${
                creditsMode
                  ? rateVal >= rateThreshold
                    ? rateColorClass(1, paceVal)
                    : "text-[#9AA7BF]"
                  : rateColorClass(rateVal, paceVal)
              }`}
            >
              {creditsMode
                ? fmtCreditsRate(rateVal, true)
                : remoteStr || pool.peerInFlight
                  ? fmtCompactRateNum(rateVal)
                  : fmtRate(rateVal)}
            </span>
          )}
        </div>

        {!creditsMode && (remoteStr || pool.peerInFlight) && (
          <span className="text-[10.5px] font-semibold tabular-nums leading-none text-violet-300 shrink-0 truncate text-crisp">
            {remoteStr || "☁···"}
          </span>
        )}
      </div>

      {/* Row 3: Active Model(s) & Count + 5h Sub-Window / Remote Peers */}
      <div className="flex items-center justify-between gap-1.5 min-w-0">
        <div className="min-w-0 truncate">{row3Left}</div>
        <div className="flex items-center gap-1 shrink-0">
          {right5hPill}
          {peerCnt > 0 && (
            <span className="text-[10px] leading-[1.15] font-semibold text-violet-300 tabular-nums shrink-0 text-crisp">
              ☁{peerCnt}
            </span>
          )}
        </div>
      </div>
    </div>
  );
};

/**
 * Full-height rounded big card inside transparent master card:
 * - Compact mode renders a sleek 2-row summary; Detailed mode renders the full 3-row precision telemetry cell.
 */
const AccountBigCard: React.FC<{
  account: AccountCardData;
  detailed: boolean;
  modelAliases?: Record<string, string>;
  t: I18nDict;
}> = ({ account, detailed, modelAliases, t }) => {
  const isDual = account.pools.length >= 2;
  const p0 = account.pools[0];
  const p1 = isDual ? account.pools[1] : null;

  return (
    <div
      className="relative h-full overflow-hidden flex-1 min-w-0 rounded-[7px] border border-[#BFD4FA]/[0.20]"
      style={{
        flexGrow: isDual ? 1.98 : 1,
        background:
          "linear-gradient(180deg, rgba(48, 62, 88, 0.90) 0%, rgba(34, 44, 66, 0.92) 55%, rgba(26, 35, 54, 0.94) 100%)",
        boxShadow:
          "inset 0 1px 0 rgba(226, 238, 255, 0.22), inset 0 -1px 0 rgba(0, 0, 0, 0.28)",
      }}
    >
      {/* Background Feathered Liquid Chambers (uniform 4px margin on all 4 sides & between sibling bars) */}
      <div className="absolute inset-0 p-[4px] flex gap-[4px] pointer-events-none">
        {p0 && (
          <div className="flex-1 h-full min-w-0">
            <FeatheredLiquidLayer pool={p0} />
          </div>
        )}
        {isDual && p1 && (
          <div className="flex-1 h-full min-w-0">
            <FeatheredLiquidLayer pool={p1} />
          </div>
        )}
      </div>

      {/* Foreground Content (2-Row Compact vs 3-Row Detailed) */}
      <div className="relative z-10 w-full h-full flex items-stretch gap-[4px]">
        {p0 &&
          (detailed ? (
            <PoolThreeRowCell displayTitle={account.name} pool={p0} modelAliases={modelAliases} t={t} />
          ) : (
            <PoolCompactTwoRowCell displayTitle={account.name} pool={p0} />
          ))}
        {isDual &&
          p1 &&
          (detailed ? (
            <PoolThreeRowCell displayTitle={p1.label || "Claude"} pool={p1} modelAliases={modelAliases} t={t} />
          ) : (
            <PoolCompactTwoRowCell displayTitle={p1.label || "Claude"} pool={p1} />
          ))}
      </div>
    </div>
  );
};

export const TaskbarStrip: React.FC<TaskbarStripProps> = ({
  snapshot,
  config,
  flyoutOpen,
  onToggleFlyout,
}) => {
  const { t } = useI18n(config.lang);
  const rootRef = useRef<HTMLDivElement | null>(null);
  const prevTierRef = useRef<TaskbarVisualTier | null>(null);
  const [measuredWidth, setMeasuredWidth] = useState<number | null>(() =>
    typeof window !== "undefined" && window.innerWidth > 0 ? window.innerWidth : null
  );

  useEffect(() => {
    const el = rootRef.current;
    const syncWidth = () => {
      const w = el?.getBoundingClientRect().width || window.innerWidth || 0;
      if (w > 0) setMeasuredWidth(w);
    };
    syncWidth();

    let ro: ResizeObserver | null = null;
    if (el && typeof ResizeObserver !== "undefined") {
      ro = new ResizeObserver((entries) => {
        const entry = entries[0];
        const w = entry?.contentRect?.width ?? el.getBoundingClientRect().width;
        if (w > 0) setMeasuredWidth(w);
      });
      ro.observe(el);
    }
    window.addEventListener("resize", syncWidth);
    return () => {
      ro?.disconnect();
      window.removeEventListener("resize", syncWidth);
    };
  }, []);

  const effectiveTier = resolveEffectiveTier(
    config.mode,
    measuredWidth,
    prevTierRef.current
  );
  prevTierRef.current = effectiveTier;

  if (!effectiveTier) {
    return null;
  }

  const totalFlights = snapshot.activeFlights.length;
  const onlinePeers = (snapshot.peers ?? []).filter((p) => p.online).length;
  const hasData = snapshot.accounts.length > 0;
  const flatPools = flattenPools(snapshot.accounts);
  const radar = radarSummary(snapshot.resetRadar);
  const eco = visualStyle(config.visualStyle) === "text";
  const degraded = radar.mode !== "off" && (!radar.healthy || radar.stale);

  const isNarrow = effectiveTier === "mini" || effectiveTier === "icon";
  const rightPillWidth =
    effectiveTier === "mini"
      ? (measuredWidth ?? 96) < 88
        ? "w-[16px]"
        : "w-[20px]"
      : effectiveTier === "stacked"
        ? "w-[22px]"
        : effectiveTier === "compact"
          ? "w-[24px]"
          : "w-[26px]";

  // Transparent master wrapper when collapsed; zero-border-shift overlay when expanded (0px squeeze!)
  return (
    <div
      ref={rootRef}
      role="button"
      tabIndex={0}
      onKeyDown={(e) => {
        if (e.key === "Enter" || e.key === " ") onToggleFlyout();
      }}
      title={t.clickToExpand}
      className={`relative w-full h-full flex items-stretch ${
        isNarrow ? "gap-[3px]" : "gap-[4px]"
      } p-0 border-0 cursor-pointer select-none transition-colors duration-100 ${
        !eco && flyoutOpen ? "bg-[#121826]/92" : "bg-transparent"
      }`}
    >
      {!eco && flyoutOpen && (
        <div
          className="absolute inset-0 pointer-events-none z-20"
          style={{
            boxShadow:
              "inset 1px 0 0 rgba(59,130,246,0.70), inset -1px 0 0 rgba(59,130,246,0.70), inset 0 -1px 0 rgba(59,130,246,0.70)",
          }}
        />
      )}

      {degraded && <span className="absolute right-px top-px size-[5px] z-20 rounded-full bg-amber-400" />}
      {eco ? (
        <div className="eco-strip w-full flex items-center justify-evenly tabular-nums whitespace-nowrap font-semibold text-white leading-none">
          {!hasData && "···"}
          {flatPools.map(({ key, displayTitle, pool }) => {
            const mark = poolIndicator(radar, pool.id);
            const id = radarPool(pool.id);
            const fallback = id === "codex" ? "龙" : id === "gemini" ? "哈" : "大";
            const tag = ["OpenAI Pro", "Google Ultra", "Claude"].includes(displayTitle)
              ? config.lang === "en" ? shortMiniTag(displayTitle) : fallback
              : Array.from(displayTitle)[0] || fallback;
            const value = isPoolCreditsMode(pool) ? fmtCreditsHero(pool.credits) : fmtPct0(pool.remPct);
            return (
              <span key={key} className="inline-flex items-center" title={displayTitle}>
                {mark && <span className={mark === "⚡" ? "text-amber-300" :
                  mark === "✓" ? "text-emerald-200" : "text-cyan-200"}>{mark}</span>}
                {tag}<span className="eco-value">{value}</span>
              </span>
            );
          })}
        </div>
      ) : (
        <RadarContext.Provider value={radar}>
          {effectiveTier === "icon" ? (
            <MiniIconButton
              pools={flatPools}
              totalFlights={totalFlights}
              onlinePeers={onlinePeers}
              flyoutOpen={flyoutOpen}
              hasData={hasData}
            />
          ) : (
            <>
              {!hasData ? (
                <div
                  className="flex-1 min-w-0 h-full rounded-[7px] flex items-center justify-center gap-1.5 px-1.5 text-[10.5px] text-[#C6D3EA] border border-[#BFD4FA]/[0.20]"
                  style={{
                    background:
                      "linear-gradient(180deg, rgba(48, 62, 88, 0.90) 0%, rgba(30, 40, 60, 0.92) 100%)",
                  }}
                >
                  <span className="w-1.5 h-1.5 rounded-full bg-amber-400 animate-live-dot shrink-0" />
                  {effectiveTier !== "mini" && (
                    <span className="truncate">{t.connectingBus}</span>
                  )}
                </div>
              ) : effectiveTier === "mini" ? (
                <MiniSlimBarsCard pools={flatPools} showTag={(measuredWidth ?? 96) >= 98} />
              ) : effectiveTier === "stacked" ? (
                <StackedBarsCard pools={flatPools} showRate={(measuredWidth ?? 184) >= 194} />
              ) : (
                snapshot.accounts.map((acc) => (
                  <AccountBigCard
                    key={acc.id}
                    account={acc}
                    detailed={effectiveTier === "detailed"}
                    modelAliases={config.modelAliases}
                    t={t}
                  />
                ))
              )}

              {/* Rightmost Independent Narrow Rounded Big Card */}
              <div
                className={`${rightPillWidth} shrink-0 h-full rounded-[7px] flex flex-col items-center justify-between py-[4px] border transition-colors ${
                  flyoutOpen
                    ? "border-[#60A5FA]/65"
                    : "border-[#BFD4FA]/[0.20] hover:border-[#BFD4FA]/[0.34]"
                }`}
                style={{
                  background: flyoutOpen
                    ? "linear-gradient(180deg, rgba(45, 68, 108, 0.94) 0%, rgba(30, 46, 78, 0.95) 100%)"
                    : "linear-gradient(180deg, rgba(48, 62, 88, 0.90) 0%, rgba(34, 44, 66, 0.92) 55%, rgba(26, 35, 54, 0.94) 100%)",
                  boxShadow:
                    "inset 0 1px 0 rgba(226, 238, 255, 0.22), inset 0 -1px 0 rgba(0, 0, 0, 0.28)",
                }}
              >
                <div className="flex flex-col items-center leading-none">
                  <span
                    className={`${
                      effectiveTier === "mini" ? "text-[9.5px]" : "text-[11px]"
                    } font-bold tabular-nums leading-none text-crisp ${
                      totalFlights > 0 ? "text-emerald-400" : "text-[#8B95AA]"
                    }`}
                  >
                    {totalFlights}
                  </span>
                  {onlinePeers > 0 && (
                    <span
                      className="w-[4px] h-[4px] rounded-full bg-violet-400 mt-[2px]"
                      title={`${onlinePeers} 台联动节点在线`}
                    />
                  )}
                </div>
                <ChevronUp
                  className={`${
                    effectiveTier === "mini" ? "w-2.5 h-2.5" : "w-3.5 h-3.5"
                  } leading-none transition-transform duration-150 ${
                    flyoutOpen ? "rotate-180 text-[#60A5FA]" : "text-[#9CA6BC]"
                  }`}
                />
              </div>
            </>
          )}
        </RadarContext.Provider>
      )}
    </div>
  );
};
