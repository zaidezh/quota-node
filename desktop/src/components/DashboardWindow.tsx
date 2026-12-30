import { predictions, windowLabel } from "../forecast";
import { ResetBanner } from "./ResetBanner";
import React, { useCallback, useEffect, useMemo, useReducer, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import {
  Clock,
  Cpu,
  Languages,
  Layers,
  Maximize2,
  Minimize2,
  Network,
  RefreshCw,
  SlidersHorizontal,
  X,
} from "lucide-react";
import type {
  AccountCardData,
  HistoryBundle,
  MeshLinkItem,
  NodeRole,
  NodeTelemetryPayload,
  QuotaPoolData,
  TelemetrySnapshot,
  UserConfig,
} from "../types";
import { useI18n, type I18nDict } from "../i18n";
import { updateTelemetry } from "../telemetryState";
import {
  CREDITS_PALETTE,
  fmtCreditsHeroNumber,
  fmtCreditsRate,
  fmtCreditsRateSummary,
  isCodexRemExhausted,
  isPoolCreditsMode,
} from "../creditsFormat";
import {
  QuotaChart,
  chooseBucketSec,
  cycleDomain,
  fmtBucketLabel,
  type AxisMode,
  type BucketDensity,
  type ViewMode,
} from "./QuotaChart";
import { VectorKnurledTimeFader } from "./VectorKnurledTimeFader";
import {
  ArchPanel,
  EngineStoragePage,
  MeshTransferPage,
} from "./NodeControlPages";

interface DashboardWindowProps {
  snapshot: TelemetrySnapshot;
  config: UserConfig;
  onRefresh: () => Promise<void>;
  onUpdateConfig: (patch: Partial<UserConfig>) => void;
}

type DashTab = "quota" | "mesh" | "engine";

function fmtResetFull(hours: number | null | undefined, t: I18nDict): string {
  if (hours === null || hours === undefined || !Number.isFinite(hours) || hours <= 0) {
    return t.resetInactive;
  }
  const d = Math.floor(hours / 24);
  const h = Math.floor(hours % 24);
  const m = Math.round((hours - Math.floor(hours)) * 60);
  if (d > 0) return t.resetDaysHours(d, h);
  if (h >= 1) return t.resetHoursMins(h, m);
  return t.resetMins(Math.max(1, m));
}

function fmtClockTime(ts: string, tSec: number): string {
  const d = tSec > 0 ? new Date(tSec * 1000) : new Date(ts);
  if (Number.isNaN(d.getTime())) return "--:--:--";
  return d.toTimeString().slice(0, 8);
}

function shortModel(m: string): string {
  return m
    .replace("gemini-4-", "g4-")
    .replace("gemini-", "g-")
    .replace("gpt-", "");
}

function poolColor(shortTag: string): string {
  if (shortTag === "GPT") return "#4EA8DE";
  if (shortTag === "CLD") return "#E58E52";
  return "#3DD598";
}

const KpiPoolCard: React.FC<{
  account: AccountCardData;
  pool: QuotaPoolData;
  windowSec: number;
  t: I18nDict;
}> = ({ account, pool, t, windowSec }) => {
  const creditsMode = isPoolCreditsMode(pool);
  const rem = creditsMode
    ? (pool.credits ?? 0) > 0
      ? 100
      : 0
    : pool.remPct !== null && pool.remPct !== undefined
      ? Math.max(0, Math.min(100, pool.remPct))
      : 0;
  const live = creditsMode ? (pool.creditsRateLive ?? 0) : (pool.rateLive ?? 0);
  const liveThreshold = creditsMode ? 0.05 : 0.005;
  const peerRate = creditsMode ? 0 : (pool.ratePeer ?? 0);
  const cloudRate = creditsMode ? 0 : (pool.rateCloud ?? 0);
  const prediction = predictions(pool, creditsMode);
  const pace = prediction.ratio;
  const accent = creditsMode ? CREDITS_PALETTE.accent : poolColor(pool.shortTag);
  const isActiveFlight = Boolean(pool.inFlight || (creditsMode && pool.peerInFlight));
  const isBurning = live >= liveThreshold || isActiveFlight;

  // Match the node's configured sustained pace strictly (`rateSustained` / `creditsRateSustained`).
  const isExhausted = creditsMode
    ? (pool.credits ?? 0) <= 0.005
    : isCodexRemExhausted(pool.remPct) &&
      (pool.credits === null || pool.credits === undefined || pool.credits <= 0.005);
  const effectiveBurn = prediction.rate ?? 0;
  const balance = creditsMode ? pool.credits : pool.remPct;
  const etaHours = isExhausted ? 0 : prediction.eta !== undefined ? prediction.eta
    : effectiveBurn > 0 && balance != null ? balance / effectiveBurn : null;
  const targetRate = creditsMode
    ? pool.hoursUntilReset && pool.hoursUntilReset > 0 && (pool.credits ?? 0) > 0
      ? (pool.credits ?? 0) / pool.hoursUntilReset
      : null
    : pool.hoursUntilReset && pool.hoursUntilReset > 0 && pool.remPct !== null && pool.remPct !== undefined
      ? pool.remPct / pool.hoursUntilReset
      : null;
  const effectivePace =
    (creditsMode ? pool.creditsPaceWindowRatio : pool.paceWindowRatio) === null ? null :
    pace !== null && pace !== undefined && Number.isFinite(pace)
      ? pace
      : targetRate && effectiveBurn > 0
        ? effectiveBurn / targetRate
        : null;
  const trimPct =
    !isExhausted && effectivePace !== null && effectivePace > 1.05
      ? Math.min(99, Math.round((1 - 1 / effectivePace) * 100))
      : null;
  const headroomPct =
    !isExhausted && effectivePace !== null && effectivePace > 0 && effectivePace <= 0.95
      ? Math.min(999, Math.round((1 / effectivePace - 1) * 100))
      : null;
  const activeThreads = (pool.activeCount ?? 0) + (pool.peerActiveCount ?? 0);
  const anchorAgeSec =
    pool.lastAnchorTs && pool.lastAnchorTs > 0
      ? Math.max(0, Math.floor(Date.now() / 1000 - pool.lastAnchorTs))
      : null;
  const anchorAgeLabel =
    anchorAgeSec === null
      ? null
      : anchorAgeSec < 60
        ? `${anchorAgeSec}s`
        : anchorAgeSec < 3600
          ? `${Math.floor(anchorAgeSec / 60)}m`
          : `${Math.floor(anchorAgeSec / 3600)}h`;

  const paceCls =
    pace === null || pace === undefined
      ? "bg-[#1D2129] text-[#9AA3B2]"
      : pace <= 0.95
        ? "bg-[#3DD598]/14 text-[#3DD598]"
        : pace <= 1.35
          ? "bg-[#E6B84C]/16 text-[#E6B84C]"
          : "bg-[#E58E52]/18 text-[#E58E52]";
  const etaForBadge = etaHours;

  return (
    <ArchPanel
      glowColor={isBurning ? accent : undefined}
      bodyClassName="quota-kpi p-4 flex flex-col justify-between gap-3"
    >
      {/* Top row: identity + pace badge */}
      <div className="flex items-center justify-between gap-2">
        <div className="flex items-center gap-2 min-w-0">
          <span
            className={`w-2 h-2 rounded-full shrink-0 ${isBurning ? "animate-live-dot" : ""}`}
            style={{ backgroundColor: isBurning ? "#E6B84C" : accent }}
          />
          <span className="text-[12.5px] font-semibold text-[#EDF0F5] truncate">
            {pool.id === "google-claude" ? pool.label : account.name}
          </span>
          <span className="text-[11px] font-mono text-[#7D8799] shrink-0">
            {creditsMode ? "CR" : pool.shortTag}
          </span>
          {creditsMode && (
            <span className="text-[10px] font-mono tabular-nums px-1.5 py-0.25 rounded-[4px] bg-[#F59E0B]/15 text-[#FBBF24]">
              {t.weeklyExhausted}
            </span>
          )}
          {activeThreads > 0 && (
            <span className="text-[10.5px] font-mono tabular-nums px-1.5 py-0.25 rounded-[4px] bg-[#3DD598]/14 text-[#3DD598]">
              ×{activeThreads}
            </span>
          )}
        </div>
        {pace !== null && pace !== undefined && (
          <span className={`text-[11px] font-mono font-semibold tabular-nums px-2 py-0.5 rounded-[4px] ${paceCls}`}>
            {pace.toFixed(2)}×
            {etaForBadge && etaForBadge > 0 && pace > 0.95
              ? ` · ${
                  etaForBadge < 1
                    ? `${Math.max(1, Math.round(etaForBadge * 60))}m`
                    : etaForBadge < 10
                      ? `${etaForBadge.toFixed(1)}h`
                      : `${Math.round(etaForBadge)}h`
                }`
              : ""}
          </span>
        )}
      </div>

      {/* Hero Readout + Burn Rate */}
      <div className="flex items-end justify-between gap-2 font-mono">
        <div className="flex items-baseline gap-1.5">
          <span className={`quota-hero text-[34px] font-bold tracking-[-0.03em] tabular-nums leading-none ${creditsMode ? "text-[#FDE68A]" : "text-[#EDF0F5]"}`}>
            {creditsMode
              ? fmtCreditsHeroNumber(pool.credits)
              : pool.remPct !== null && pool.remPct !== undefined
                ? pool.remPct.toFixed(2)
                : "--.--"}
          </span>
          <span className="text-[14px] font-medium text-[#7D8799]">
            {creditsMode ? "cr" : "%"}
          </span>
          {!creditsMode &&
            pool.estUncertaintyPct !== null &&
            pool.estUncertaintyPct !== undefined &&
            pool.estUncertaintyPct > 0.004 && (
              <span className="text-[11px] text-[#7D8799] tabular-nums">
                ±{pool.estUncertaintyPct.toFixed(2)}%
              </span>
            )}
        </div>

        <div className="text-right tabular-nums">
          <div
            className={`text-[14px] font-semibold leading-none ${
              live >= liveThreshold
                ? "text-[#E6B84C]"
                : isActiveFlight
                  ? "text-[#E6B84C] animate-live-dot"
                  : "text-[#687182]"
            }`}
          >
            {live >= liveThreshold
              ? creditsMode
                ? fmtCreditsRate(live, true)
                : `-${live.toFixed(2)}%/h`
              : isActiveFlight
                ? "···"
                : creditsMode
                  ? "0cr/h"
                  : "0.00%/h"}
          </div>
          {!creditsMode &&
            (cloudRate >= 0.005 ? (
              <div className="text-[11px] font-medium text-[#F472B6] mt-1">
                ☁ {t.unlinkedBurn} -{cloudRate.toFixed(2)}%/h
              </div>
            ) : peerRate >= 0.005 || pool.peerInFlight ? (
              <div className="text-[11px] font-medium text-[#A896F5] mt-1">
                {peerRate >= 0.005 ? `${t.peerBurn} -${peerRate.toFixed(2)}%/h` : `${t.peerBurn} ···`}
              </div>
            ) : null)}
        </div>
      </div>

      {/* Clean slim progress track */}
      <div className="h-[5px] w-full rounded-full bg-[#0E1014] overflow-hidden">
        <div
          className="h-full rounded-full transition-[width] duration-200"
          style={{ width: `${rem}%`, backgroundColor: accent }}
        />
      </div>

      {/* Endurance & Concurrency Advisor Strip */}
      <div className="flex items-center justify-between gap-2 text-[11px] font-mono tabular-nums pt-0.5 border-t border-white/[0.05]">
        <div className="flex items-center gap-2 min-w-0">
          <span className="text-[#7D8799]">{t.enduranceLabel} · {windowLabel(windowSec)}</span>
          <span
            className={
              isExhausted ||
              (etaHours !== null && pool.hoursUntilReset && etaHours < pool.hoursUntilReset)
                ? "text-[#E58E52] font-semibold"
                : "text-[#3DD598] font-medium"
            }
          >
            {isExhausted
              ? t.exhaustedLabel
              : etaHours !== null
                ? fmtResetFull(etaHours, t)
                : prediction.rate === 0 ? "∞" : "—"}
          </span>
        </div>
        <div className="flex items-center gap-1.5 shrink-0">
          {trimPct !== null ? (
            <span className="px-1.5 py-0.5 rounded-[4px] bg-[#E58E52]/16 text-[#E58E52] font-semibold">
              {t.trimConcurrency} -{trimPct}%
            </span>
          ) : headroomPct !== null ? (
            <span className="px-1.5 py-0.5 rounded-[4px] bg-[#3DD598]/12 text-[#3DD598]">
              {t.headroomLabel} +{headroomPct}%
            </span>
          ) : null}
        </div>
      </div>

      {/* Micro Context Row (Tufte proximity) */}
      <div className="flex items-center justify-between gap-2 text-[11px] text-[#7D8799] tabular-nums font-mono">
        <div className="flex items-center gap-2.5 flex-wrap">
          {creditsMode ? (
            <>
              {pool.creditsRate1h !== null && pool.creditsRate1h !== undefined && (
                <span>
                  1h <strong className="text-[#C6CEDD] font-medium">{fmtCreditsRateSummary(pool.creditsRate1h)}</strong>
                </span>
              )}
              {pool.creditsRate6h !== null && pool.creditsRate6h !== undefined && (
                <span>
                  6h <strong className="text-[#C6CEDD] font-medium">{fmtCreditsRateSummary(pool.creditsRate6h)}</strong>
                </span>
              )}
              {anchorAgeLabel && (
                <span>
                  <strong className="text-[#C6CEDD] font-medium">{anchorAgeLabel}</strong>
                </span>
              )}
            </>
          ) : (
            <>
              {pool.rate1h !== null && pool.rate1h !== undefined && (
                <span>
                  1h <strong className="text-[#C6CEDD] font-medium">{pool.rate1h.toFixed(2)}</strong>
                </span>
              )}
              {pool.rate6h !== null && pool.rate6h !== undefined && (
                <span>
                  6h <strong className="text-[#C6CEDD] font-medium">{pool.rate6h.toFixed(2)}</strong>
                </span>
              )}
              {pool.subIntPct !== null && pool.subIntPct !== undefined && (
                <span>
                  {t.serverShort}{" "}
                  <strong className="text-[#C6CEDD] font-medium">{pool.subIntPct.toFixed(0)}%</strong>
                  {anchorAgeLabel ? ` · ${anchorAgeLabel}` : ""}
                </span>
              )}
            </>
          )}
          {pool.window5hPct !== null && pool.window5hPct !== undefined && (
            <span>
              5h <strong className="text-[#3DD598] font-medium">{pool.window5hPct.toFixed(0)}%</strong>
            </span>
          )}
        </div>
        <span className="inline-flex items-center gap-1 shrink-0 text-[#9AA3B2]">
          <Clock className="w-3 h-3 text-[#687182]" />
          {fmtResetFull(pool.hoursUntilReset, t)}
        </span>
      </div>
    </ArchPanel>
  );
};

export function createCoalescedHistoryLoader(
  fetcher: (hours: number) => Promise<HistoryBundle>,
  onCommit: (bundle: HistoryBundle) => void,
  isActive: () => boolean = () => true,
  onError?: () => void
) {
  let epoch = 0;
  let inFlightHours: number | null = null;
  let pendingHours: number | null = null;
  let committedRev: number | null = null;
  let committedGen: number | null = null;

  const run = async (h: number, runEpoch: number): Promise<void> => {
    inFlightHours = h;
    try {
      const b = await fetcher(h);
      if (runEpoch === epoch) {
        const gen =
          typeof b.daemonGen === "number" && Number.isFinite(b.daemonGen)
            ? b.daemonGen
            : null;
        const rev =
          typeof b.codexStateRev === "number" && Number.isFinite(b.codexStateRev)
            ? b.codexStateRev
            : null;
        const genChanged =
          gen !== null && committedGen !== null && gen !== committedGen;
        // Enforce monotonic revision ordering within one daemon generation even across
        // window changes (R31-15), while resetting the revision epoch on daemon restart (R29-02).
        const canCommit =
          genChanged ||
          committedRev === null ||
          rev === null ||
          rev >= committedRev;
        if (canCommit) {
          if (gen !== null) committedGen = gen;
          if (genChanged) {
            committedRev = rev;
          } else if (rev !== null) {
            committedRev = rev;
          }
          onCommit(b);
        }
      }
    } catch {
      // keep previous chart data
      if (runEpoch === epoch) onError?.();
    } finally {
      if (runEpoch === epoch) {
        inFlightHours = null;
        const next = pendingHours;
        pendingHours = null;
        if (next !== null && isActive()) {
          void run(next, epoch);
        }
      }
    }
  };

  return (h: number): Promise<void> => {
    if (inFlightHours !== null) {
      if (inFlightHours === h) {
        // Coalesce overlapping refreshes for the same window into one trailing reload
        // so continuously advancing revisions never starve history commits.
        if (isActive()) {
          pendingHours = h;
        }
        return Promise.resolve();
      }
      // Window changed (e.g., 7d <-> all): supersede stale-window responses immediately.
      epoch += 1;
      pendingHours = null;
      return run(h, epoch);
    }
    return run(h, epoch);
  };
}

/**
 * Pure material-change signature for Codex history refresh triggering (H1/R30-02/R30-03).
 * Intentionally EXCLUDES `lastAnchorTs` so flat-balance timestamp-only official confirmations
 * never trigger 64 req/min full-history storms, while still reacting immediately to genuine
 * balance/credits/mode/reset/daemon-generation transitions.
 */
export function buildCodexMaterialSig(
  daemonGen: number | null | undefined,
  codexPool: QuotaPoolData | undefined
): string | null {
  if (!codexPool) return null;
  const genPart =
    typeof daemonGen === "number" && Number.isFinite(daemonGen) ? String(daemonGen) : "";
  const remPart =
    typeof codexPool.lastAnchorRemPct === "number" && Number.isFinite(codexPool.lastAnchorRemPct)
      ? String(codexPool.lastAnchorRemPct)
      : "";
  const creditsPart =
    typeof codexPool.credits === "number" && Number.isFinite(codexPool.credits)
      ? String(Math.round(codexPool.credits * 100))
      : "";
  const modePart = codexPool.creditsMode ? "1" : "0";
  const resetPart = codexPool.resetTime ?? "";
  return `${genPart}|${remPart}|${modePart}|${creditsPart}|${resetPart}`;
}

export const DashboardWindow: React.FC<DashboardWindowProps> = ({
  snapshot,
  config,
  onRefresh,
  onUpdateConfig,
}) => {
  const { lang, t } = useI18n(config.lang);
  const [activeTab, setActiveTab] = useState<DashTab>("quota");
  const [axisMode, setAxisMode] = useState<AxisMode>("reset_align");
  const [viewMode, setViewMode] = useState<ViewMode>("buckets");
  const [density, setDensity] = useState<BucketDensity>("ultra");
  const [autoZoom, setAutoZoom] = useState<boolean>(false);
  const [show5h, setShow5h] = useState<boolean>(false);
  const [hours, setHours] = useState<number>(24);
  const [historyFetchHours, setHistoryFetchHours] = useState<number>(168);
  const [chartExpanded, setChartExpanded] = useState<boolean>(false);
  const [nowUnix, setNowUnix] = useState<number>(() => Math.floor(Date.now() / 1000));
  const [rangeFrom, setRangeFrom] = useState<number>(() => Math.floor(Date.now() / 1000) - 24 * 3600);
  const [rangeTo, setRangeTo] = useState<number>(() => Math.floor(Date.now() / 1000));
  const [pinEndToNow, setPinEndToNow] = useState<boolean>(true);
  const [previewFrom, setPreviewFrom] = useState<number | null>(null);
  const [previewTo, setPreviewTo] = useState<number | null>(null);
  const [history, setHistory] = useState<HistoryBundle | null>(null);
  const [{ data: nodeTelemetry, pollError }, updateNode] = useReducer(updateTelemetry, {
    data: null,
    pollError: null,
  });
  const [nodeError, setNodeError] = useState<string | null>(null);
  const [refreshing, setRefreshing] = useState(false);
  const [showSettings, setShowSettings] = useState(false);

  const [openaiName, setOpenaiName] = useState(config.openaiName);
  const [googleName, setGoogleName] = useState(config.googleName);
  const [claudeName, setClaudeName] = useState(config.claudeName ?? "");
  const [aliasMapDraft, setAliasMapDraft] = useState<Record<string, string>>(
    () => ({ ...(config.modelAliases ?? {}) })
  );
  const effectivePaceWindowSec = snapshot.paceWindowSec ?? 300;
  const [pendingWindow, setPendingWindow] = useState<number | null>(null);
  const offline = snapshot.source === "none" || !!snapshot.error || !!pollError;
  useEffect(() => {
    if (pendingWindow === null) return;
    if (snapshot.paceWindowSec === pendingWindow || offline) {
      setPendingWindow(null);
      setPaceWindowDraft(String(effectivePaceWindowSec));
      return;
    }
    const timeout = setTimeout(() => {
      setPendingWindow(null);
      setPaceWindowDraft(String(effectivePaceWindowSec));
      setNodeError(lang === "en" ? "Window not confirmed" : "未确认预测窗口，已恢复节点值");
    }, 15000);
    return () => clearTimeout(timeout);
  }, [pendingWindow, offline, effectivePaceWindowSec, snapshot.paceWindowSec, lang]);
  const [paceWindowDraft, setPaceWindowDraft] = useState<string>(() =>
    String(effectivePaceWindowSec)
  );
  const paceWindowDirtyRef = useRef<boolean>(false);

  useEffect(() => {
    setOpenaiName(config.openaiName);
    setGoogleName(config.googleName);
    setClaudeName(config.claudeName ?? "");
    setAliasMapDraft({ ...(config.modelAliases ?? {}) });
  }, [config.openaiName, config.googleName, config.claudeName, config.modelAliases]);

  useEffect(() => {
    if (!paceWindowDirtyRef.current) {
      setPaceWindowDraft(String(effectivePaceWindowSec));
    }
  }, [effectivePaceWindowSec]);

  // Extract distinct (model, pool) pairs from history ONCE when history changes
  // (never iterate 100k bucketEvents on every 1-second live telemetry tick!).
  const historyDiscoveredModels = useMemo(() => {
    const seen = new Map<string, string>();
    for (const ev of history?.bucketEvents ?? []) {
      if (ev.unlinked || ev.model === "__unlinked__") continue;
      const m = ev.model.trim();
      if (m && !seen.has(m)) {
        seen.set(m, ev.pool);
      }
    }
    return Array.from(seen.entries());
  }, [history?.bucketEvents]);

  // Dynamically discover every observed model across fitting, active flights, history & saved aliases
  const detectedModels = useMemo(() => {
    type Entry = { model: string; pool: "GPT" | "GEM" | "CLD" | "CUSTOM"; autoShort: string; observed: boolean };
    const map = new Map<string, Entry>();
    const inferPool = (rawPool?: string, model?: string): Entry["pool"] => {
      const p = (rawPool ?? "").toLowerCase();
      if (p.includes("codex") || p.includes("gpt") || p.includes("openai")) return "GPT";
      if (p.includes("claude") || p.includes("cld")) return "CLD";
      if (p.includes("gem") || p.includes("agy")) return "GEM";
      const m = (model ?? "").toLowerCase();
      if (m.includes("claude") || m.includes("opus") || m.includes("sonnet") || m.includes("haiku")) return "CLD";
      if (m.includes("gpt") || m.includes("astra") || m.includes("sol") || m.includes("terra") || m.startsWith("o3") || m.startsWith("o4")) return "GPT";
      if (m.includes("gem") || m.includes("neon") || m.includes("carbon") || m.includes("hydrogen") || m.includes("helium") || m.includes("flash")) return "GEM";
      return "CUSTOM";
    };
    const upsert = (model: string, rawPool?: string, autoShort?: string, observed = true) => {
      const key = model.trim();
      if (!key || key === "__unlinked__") return;
      const prev = map.get(key);
      const pool = prev && prev.pool !== "CUSTOM" ? prev.pool : inferPool(rawPool, key);
      const bestShort =
        (autoShort && autoShort.trim()) ||
        prev?.autoShort ||
        shortModel(key);
      map.set(key, { model: key, pool, autoShort: bestShort, observed: (prev?.observed ?? false) || observed });
    };
    for (const f of nodeTelemetry?.fitting?.models ?? []) {
      upsert(f.model, f.pool, f.short_name, true);
    }
    for (const acc of snapshot.accounts) {
      for (const p of acc.pools) {
        for (const m of p.activeModels ?? []) {
          upsert(m.model, p.shortTag, m.shortName, true);
        }
      }
    }
    for (const fl of snapshot.activeFlights) {
      upsert(fl.model, fl.channel, undefined, true);
    }
    for (const [model, pool] of historyDiscoveredModels) {
      upsert(model, pool, undefined, true);
    }
    for (const [key, val] of Object.entries(aliasMapDraft)) {
      if (val.trim()) upsert(key, undefined, undefined, false);
    }
    const order: Record<Entry["pool"], number> = { GPT: 0, GEM: 1, CLD: 2, CUSTOM: 3 };
    return Array.from(map.values()).sort(
      (a, b) => order[a.pool] - order[b.pool] || a.model.localeCompare(b.model)
    );
  }, [nodeTelemetry?.fitting?.models, snapshot.accounts, snapshot.activeFlights, historyDiscoveredModels, aliasMapDraft]);

  const commitPaceWindowSec = async (rawSec: number) => {
    if (offline || pendingWindow !== null || !Number.isFinite(rawSec)) return;
    const clamped = Math.min(86400, Math.max(30, Math.round(rawSec)));
    paceWindowDirtyRef.current = false;
    setPaceWindowDraft(String(clamped));
    setPendingWindow(clamped);
    await handleUpdateNodeConfig({ pace_window_sec: clamped });
    void onRefresh();
  };

  const handleSaveSettings = () => {
    const cleanedAliases: Record<string, string> = {};
    for (const [k, v] of Object.entries(aliasMapDraft)) {
      const kt = k.trim();
      const vt = v.trim();
      if (kt && vt) cleanedAliases[kt] = vt;
    }
    onUpdateConfig({
      openaiName: openaiName.trim() || "OpenAI Pro",
      googleName: googleName.trim() || "Google Ultra",
      claudeName: claudeName.trim(),
      modelAliases: cleanedAliases,
    });
    const parsedPace = Number(paceWindowDraft.trim());
    if (Number.isFinite(parsedPace) && parsedPace > 0) {
      const clamped = Math.min(86400, Math.max(30, Math.round(parsedPace)));
      if (clamped !== effectivePaceWindowSec) {
        void commitPaceWindowSec(clamped);
      } else {
        paceWindowDirtyRef.current = false;
        setPaceWindowDraft(String(clamped));
      }
    } else {
      paceWindowDirtyRef.current = false;
      setPaceWindowDraft(String(effectivePaceWindowSec));
    }
  };

  const [docVisible, setDocVisible] = useState<boolean>(
    () => (typeof document === "undefined" ? true : document.visibilityState !== "hidden")
  );
  useEffect(() => {
    if (typeof document === "undefined") return;
    const onVis = () => setDocVisible(document.visibilityState !== "hidden");
    document.addEventListener("visibilitychange", onVis);
    return () => document.removeEventListener("visibilitychange", onVis);
  }, []);

  const quotaHistoryActive = docVisible && activeTab === "quota";
  const quotaHistoryActiveRef = useRef<boolean>(quotaHistoryActive);
  quotaHistoryActiveRef.current = quotaHistoryActive;

  const liveDaemonGen =
    typeof snapshot.daemonGen === "number" && Number.isFinite(snapshot.daemonGen)
      ? snapshot.daemonGen
      : null;
  const codexLivePool = snapshot.accounts[0]?.pools[0];
  const codexMaterialSig = buildCodexMaterialSig(liveDaemonGen, codexLivePool);
  const currentMaterialSigRef = useRef<string | null>(codexMaterialSig);
  currentMaterialSigRef.current = codexMaterialSig;
  const fetchStartMaterialSigRef = useRef<string | null>(null);
  const resolvedMaterialSigRef = useRef<string | null>(null);
  const lastHistoryFetchMsRef = useRef<number>(0);
  const [historyRetryTick, setHistoryRetryTick] = useState<number>(0);
  const historyTimerRef = useRef<number | null>(null);
  const schedulerEpochRef = useRef<number>(0);
  const attemptedGenRef = useRef<number | null>(null);

  const historyLoaderRef = useRef<((h: number) => Promise<void>) | null>(null);
  if (!historyLoaderRef.current) {
    historyLoaderRef.current = createCoalescedHistoryLoader(
      (h) => {
        fetchStartMaterialSigRef.current = currentMaterialSigRef.current;
        return invoke<HistoryBundle>("get_history", { hours: h });
      },
      (b) => {
        resolvedMaterialSigRef.current = fetchStartMaterialSigRef.current;
        setHistory(b);
      },
      () => quotaHistoryActiveRef.current,
      () => {
        // Bounded trailing retry if a material- or generation-triggered history request failed (R30-02/R31-01).
        if (
          quotaHistoryActiveRef.current &&
          currentMaterialSigRef.current !== null &&
          resolvedMaterialSigRef.current !== currentMaterialSigRef.current
        ) {
          setHistoryRetryTick((n) => n + 1);
        }
      }
    );
  }

  const loadHistory = useCallback((h: number) => {
    lastHistoryFetchMsRef.current = Date.now();
    return historyLoaderRef.current ? historyLoaderRef.current(h) : Promise.resolve();
  }, []);

  const loadNodeTelemetry = useCallback(async () => {
    try {
      const data = await invoke<NodeTelemetryPayload>("node_api_request", {
        method: "GET",
        path: "/api/node/telemetry",
        body: null,
      });
      if (data && data.node) {
        updateNode({ data });
        setNodeError(null);
      }
    } catch (e) {
      updateNode({ pollError: String(e) });
    }
  }, []);

  const fixedViewportNeedsAllHistory =
    quotaHistoryActive &&
    axisMode === "unified" &&
    !pinEndToNow &&
    historyFetchHours !== 0 &&
    rangeFrom < Math.max(nowUnix, Math.floor(Date.now() / 1000)) - 165 * 3600;

  // Unified single-deadline history scheduler (H1 + R29-02 + R30-02 + R30-03 + R30-09 + R31-01 + R31-02 + M9):
  // - Pauses completely when hidden or on non-Quota tabs (Mesh / Engine / Storage).
  // - Promotes aging fixed viewports (>165h) BEFORE issuing a fetch so visibility restoration
  //   never fires overlapping 168h + 0h requests (R30-09 / R31-02), without re-running on 1s ticks.
  // - Treats a newly observed daemonGen transition as immediate ONCE, then enforces the 1.5s
  //   anti-storm retry floor on repeated IPC failures (R31-01).
  // - Guards every `.finally` and timeout callback with `schedulerEpochRef` so superseded
  //   requests can never cancel or reinstall an obsolete periodic timer (R31-02).
  const prevSchedulerKeyRef = useRef<string>("");
  useEffect(() => {
    const myEpoch = ++schedulerEpochRef.current;
    let cancelled = false;
    if (historyTimerRef.current !== null) {
      window.clearTimeout(historyTimerRef.current);
      historyTimerRef.current = null;
    }
    if (!quotaHistoryActive) {
      prevSchedulerKeyRef.current = "";
      return () => {
        cancelled = true;
      };
    }

    // Check aging fixed historical viewport coverage synchronously BEFORE fetching (R30-09).
    if (fixedViewportNeedsAllHistory) {
      setHistoryFetchHours(0);
      return () => {
        cancelled = true;
      };
    }

    const schedulerKey = `${historyFetchHours}`;
    const activatedOrWindowChanged = prevSchedulerKeyRef.current !== schedulerKey;
    prevSchedulerKeyRef.current = schedulerKey;

    const histGen =
      typeof history?.daemonGen === "number" && Number.isFinite(history.daemonGen)
        ? history.daemonGen
        : null;
    const daemonGenChanged =
      liveDaemonGen !== null && histGen !== null && liveDaemonGen !== histGen;
    const firstGenAttempt =
      daemonGenChanged && attemptedGenRef.current !== liveDaemonGen;
    if (firstGenAttempt) {
      attemptedGenRef.current = liveDaemonGen;
    } else if (!daemonGenChanged && liveDaemonGen !== null) {
      attemptedGenRef.current = liveDaemonGen;
    }

    const materialUnresolved =
      codexMaterialSig !== null &&
      resolvedMaterialSigRef.current !== null &&
      resolvedMaterialSigRef.current !== codexMaterialSig;
    const preInitMaterialChanged =
      history !== null &&
      codexMaterialSig !== null &&
      resolvedMaterialSigRef.current === null;

    const nowMs = Date.now();
    const elapsed = nowMs - lastHistoryFetchMsRef.current;

    let delayMs: number;
    if (activatedOrWindowChanged || firstGenAttempt) {
      delayMs = 0;
    } else if (daemonGenChanged || materialUnresolved || preInitMaterialChanged) {
      delayMs = elapsed >= 1500 ? 0 : Math.max(250, 1500 - elapsed);
    } else {
      delayMs = Math.max(250, 15000 - elapsed);
    }

    const targetHours = historyFetchHours;
    const schedulePeriodic = () => {
      if (cancelled || schedulerEpochRef.current !== myEpoch || !quotaHistoryActiveRef.current) {
        return;
      }
      if (historyTimerRef.current !== null) {
        window.clearTimeout(historyTimerRef.current);
      }
      historyTimerRef.current = window.setTimeout(() => {
        if (cancelled || schedulerEpochRef.current !== myEpoch || !quotaHistoryActiveRef.current) {
          return;
        }
        void loadHistory(targetHours).finally(schedulePeriodic);
      }, 15000);
    };

    if (delayMs === 0) {
      void loadHistory(targetHours).finally(schedulePeriodic);
    } else {
      historyTimerRef.current = window.setTimeout(() => {
        if (cancelled || schedulerEpochRef.current !== myEpoch || !quotaHistoryActiveRef.current) {
          return;
        }
        void loadHistory(targetHours).finally(schedulePeriodic);
      }, delayMs);
    }

    return () => {
      cancelled = true;
      if (historyTimerRef.current !== null) {
        window.clearTimeout(historyTimerRef.current);
        historyTimerRef.current = null;
      }
    };
  }, [
    quotaHistoryActive,
    fixedViewportNeedsAllHistory,
    historyFetchHours,
    codexMaterialSig,
    liveDaemonGen,
    history?.daemonGen,
    history?.codexStateRev,
    historyRetryTick,
    loadHistory,
  ]);

  useEffect(() => {
    if (hours === 0 && pinEndToNow && history?.series?.length) {
      const earliest = Math.floor(history.series[0].t);
      setRangeFrom((prev) => (earliest < prev ? earliest : prev));
    }
  }, [hours, pinEndToNow, history]);

  useEffect(() => {
    if (!docVisible) return;
    const tick = () => {
      const now = Math.floor(Date.now() / 1000);
      setNowUnix(now);
      if (pinEndToNow) {
        setRangeTo(now);
        if (hours > 0) {
          setRangeFrom(now - hours * 3600);
        }
      }
    };
    tick();
    const id = window.setInterval(tick, 1000);
    return () => window.clearInterval(id);
  }, [pinEndToNow, hours, docVisible]);

  const applyPresetHours = useCallback(
    (h: number) => {
      const now = Math.floor(Date.now() / 1000);
      setAxisMode("unified");
      setHours(h);
      setHistoryFetchHours(h === 0 ? 0 : Math.max(168, h));
      setPreviewFrom(null);
      setPreviewTo(null);
      setPinEndToNow(true);
      setRangeTo(now);
      if (h > 0) {
        setRangeFrom(now - h * 3600);
      } else {
        const earliest = history?.series[0]?.t ?? now - 24 * 3600;
        setRangeFrom(Math.floor(earliest));
      }
    },
    [history]
  );

  const handleChartZoom = useCallback((nextFrom: number, nextTo: number) => {
    const now = Math.floor(Date.now() / 1000);
    setAxisMode("unified");
    setHours(-1);
    setHistoryFetchHours((prev) => (prev === 0 || nextFrom < now - 165 * 3600 ? 0 : prev));
    setPinEndToNow(false);
    setPreviewFrom(null);
    setPreviewTo(null);
    setRangeFrom(nextFrom);
    setRangeTo(nextTo);
  }, []);

  useEffect(() => {
    if (!docVisible) return;
    void loadNodeTelemetry();
    const id = window.setInterval(() => void loadNodeTelemetry(), 2500);
    return () => window.clearInterval(id);
  }, [loadNodeTelemetry, docVisible]);

  // Memoize QuotaChart pool props on primitive fields (H6) and leave `creditsMode` undefined
  // when live Codex telemetry is unavailable so failed `/live` polls cannot force `%` axis (R30-07).
  const codexPoolLive = snapshot.accounts[0]?.pools[0];
  const geminiPoolLive = snapshot.accounts[1]?.pools[0];
  const claudePoolLive = snapshot.accounts[1]?.pools[1];
  const parsePoolResetUnix = (p: QuotaPoolData | undefined, nowU: number): number | null => {
    if (!p) return null;
    if (p.resetTime) {
      const ms = Date.parse(p.resetTime);
      if (Number.isFinite(ms)) return Math.floor(ms / 1000);
    }
    if (p.hoursUntilReset && p.hoursUntilReset > 0) {
      return Math.floor(nowU + p.hoursUntilReset * 3600);
    }
    return null;
  };
  const pickPoolRate = (p?: QuotaPoolData) => predictions(p, false).rate ?? 0;

  const codexNameVal = snapshot.accounts[0]?.name || config.openaiName;
  const codexRemPctVal = codexPoolLive?.remPct ?? null;
  const codexServerRemIntVal = codexPoolLive?.subIntPct ?? null;
  const codexLastAnchorTsVal = codexPoolLive?.lastAnchorTs ?? null;
  const codexStateRevVal = codexPoolLive?.stateRev ?? null;
  const codexRateVal = pickPoolRate(codexPoolLive);
  const codexResetUnixVal = parsePoolResetUnix(codexPoolLive, nowUnix);
  const codexCreditsVal = codexPoolLive?.credits ?? null;
  // Preserve omitted live `creditsMode` provenance (R29-P2-01 / R31-09): only forward an explicit
  // boolean so QuotaChart can fall back to authoritative history when live mode is omitted.
  const codexCreditsModeVal =
    codexPoolLive && typeof codexPoolLive.creditsMode === "boolean"
      ? codexPoolLive.creditsMode
      : undefined;
  const codexCreditsRateVal = predictions(codexPoolLive, true).rate ?? 0;

  const geminiNameVal = snapshot.accounts[1]?.name || config.googleName;
  const geminiRemPctVal = geminiPoolLive?.remPct ?? null;
  const geminiRateVal = pickPoolRate(geminiPoolLive);
  const geminiResetUnixVal = parsePoolResetUnix(geminiPoolLive, nowUnix);

  const claudeNameVal = claudePoolLive?.label || config.claudeName || config.googleName;
  const claudeRemPctVal = claudePoolLive?.remPct ?? null;
  const claudeRateVal = pickPoolRate(claudePoolLive);
  const claudeResetUnixVal = parsePoolResetUnix(claudePoolLive, nowUnix);

  const chartPools = useMemo(
    () => ({
      codex: {
        name: codexNameVal,
        remPct: codexRemPctVal,
        serverRemInt: codexServerRemIntVal,
        lastAnchorTs: codexLastAnchorTsVal,
        stateRev: codexStateRevVal,
        ratePctPerH: codexRateVal,
        prediction: predictions(codexPoolLive, false),
        creditPrediction: predictions(codexPoolLive, true),
        windowSec: effectivePaceWindowSec,
        resetUnix: codexResetUnixVal,
        credits: codexCreditsVal,
        creditsMode: codexCreditsModeVal,
        creditsRatePerH: codexCreditsRateVal,
      },
      gemini: {
        name: geminiNameVal,
        remPct: geminiRemPctVal,
        ratePctPerH: geminiRateVal,
        prediction: predictions(geminiPoolLive, false),
        windowSec: effectivePaceWindowSec,
        resetUnix: geminiResetUnixVal,
      },
      claude: {
        name: claudeNameVal,
        remPct: claudeRemPctVal,
        ratePctPerH: claudeRateVal,
        prediction: predictions(claudePoolLive, false),
        windowSec: effectivePaceWindowSec,
        resetUnix: claudeResetUnixVal,
      },
    }),
    [
      effectivePaceWindowSec, codexPoolLive, geminiPoolLive, claudePoolLive,
      codexNameVal,
      codexRemPctVal,
      codexServerRemIntVal,
      codexLastAnchorTsVal,
      codexStateRevVal,
      codexRateVal,
      codexResetUnixVal,
      codexCreditsVal,
      codexCreditsModeVal,
      codexCreditsRateVal,
      geminiNameVal,
      geminiRemPctVal,
      geminiRateVal,
      geminiResetUnixVal,
      claudeNameVal,
      claudeRemPctVal,
      claudeRateVal,
      claudeResetUnixVal,
    ]
  );

  const handleRefresh = async () => {
    setRefreshing(true);
    try {
      await onRefresh();
      await Promise.all([
        loadHistory(historyFetchHours),
        loadNodeTelemetry(),
      ]);
    } finally {
      window.setTimeout(() => setRefreshing(false), 320);
    }
  };

  const handleUpdateNodeConfig = async (patch: {
    roles?: NodeRole[];
    default_proxy?: string;
    anchor_lease_sec?: number;
    pace_window_sec?: number;
    claude_auto_start_cycle?: boolean;
  }) => {
    try {
      const data = await invoke<NodeTelemetryPayload>("node_api_request", {
        method: "PUT",
        path: "/api/node/config",
        body: patch,
      });
      if (patch.pace_window_sec !== undefined && data?.node?.pace_window_sec !== patch.pace_window_sec) {
        throw new Error(lang === "en" ? "Window update rejected" : "节点未接受窗口更新");
      }
      if (data && data.node) {
        updateNode({ data });
        setNodeError(null);
      }
    } catch (e) {
      if (patch.pace_window_sec !== undefined) {
        setPendingWindow(null);
        setPaceWindowDraft(String(effectivePaceWindowSec));
      }
      setNodeError(String(e));
    }
  };

  const handleUpsertLink = async (link: MeshLinkItem): Promise<boolean> => {
    try {
      const data = await invoke<NodeTelemetryPayload>("node_api_request", {
        method: "POST",
        path: "/api/node/links",
        body: link,
      });
      if (data && data.node) {
        updateNode({ data });
        setNodeError(null);
        return true;
      }
    } catch (e) {
      setNodeError(String(e));
    }
    return false;
  };

  const handleDeleteLink = async (id: string) => {
    try {
      const data = await invoke<NodeTelemetryPayload>("node_api_request", {
        method: "DELETE",
        path: `/api/node/links/${encodeURIComponent(id)}`,
        body: null,
      });
      if (data && data.node) {
        updateNode({ data });
        setNodeError(null);
      }
    } catch (e) {
      setNodeError(String(e));
    }
  };

  const handleCompactArchive = async () => {
    try {
      await invoke("node_api_request", {
        method: "POST",
        path: "/api/node/archive/compact",
        body: null,
      });
      setNodeError(null);
      await loadNodeTelemetry();
    } catch (e) {
      setNodeError(String(e));
    }
  };

  const toggleLang = () => {
    onUpdateConfig({ lang: lang === "zh" ? "en" : "zh" });
  };

  const allPools: Array<{ account: AccountCardData; pool: QuotaPoolData }> = [];
  for (const acc of snapshot.accounts) {
    for (const p of acc.pools) {
      allPools.push({ account: acc, pool: p });
    }
  }

  const tabs: Array<{ id: DashTab; label: string; icon: React.ReactNode }> = [
    { id: "quota", label: t.tabQuota, icon: <Layers className="w-3.5 h-3.5" /> },
    { id: "mesh", label: t.tabMesh, icon: <Network className="w-3.5 h-3.5" /> },
    { id: "engine", label: t.tabEngine, icon: <Cpu className="w-3.5 h-3.5" /> },
  ];

  const onlineLinksCount = nodeTelemetry
    ? nodeTelemetry.links.filter((l) => l.online).length
    : 0;
  const totalLinksCount = nodeTelemetry ? nodeTelemetry.links.length : 0;

  return (
    <div className="w-full h-screen flex flex-col arch-canvas text-[#EDF0F5] overflow-hidden">
      {/* Calm Architectural Header */}
      <header className="shrink-0 flex items-center justify-between gap-3 px-5 h-[48px] border-b border-white/[0.07] bg-[#12151B]/95">
        <div className="flex items-center gap-6 min-w-0 h-full">
          {/* Brand wordmark */}
          <div className="flex items-center gap-2 shrink-0">
            <span className="w-2 h-2 rounded-full bg-[#E6B84C]" />
            <span className="text-[13px] font-semibold tracking-[0.06em] text-[#EDF0F5] font-mono">
              QUOTA·NODE
            </span>
          </div>

          {/* 3 Clean Tabs with restrained amber underline */}
          <nav className="flex items-center gap-1 h-full">
            {tabs.map((tab) => {
              const on = activeTab === tab.id;
              return (
                <button
                  key={tab.id}
                  type="button"
                  onClick={() => setActiveTab(tab.id)}
                  className={`relative h-full inline-flex items-center gap-1.5 px-3 text-[12.5px] font-medium transition-colors cursor-pointer ${
                    on ? "text-[#EDF0F5]" : "text-[#8A94A6] hover:text-[#D7DCE6]"
                  }`}
                >
                  <span className={on ? "text-[#E6B84C]" : "text-[#687182]"}>{tab.icon}</span>
                  <span>{tab.label}</span>
                  {on && (
                    <span className="absolute inset-x-2 bottom-0 h-[2px] rounded-t-full bg-[#E6B84C]" />
                  )}
                </button>
              );
            })}
          </nav>
        </div>

        {/* Right Controls (clean global tools only; chart controls live on the trajectory toolbar!) */}
        <div className="flex items-center gap-2 shrink-0">
          <button
            type="button"
            onClick={toggleLang}
            className="arch-control inline-flex items-center gap-1 px-2.5 py-1 text-[11.5px] font-sans font-medium text-[#D7DCE6] cursor-pointer"
            title={t.language}
          >
            <Languages className="w-3.5 h-3.5 text-[#E6B84C]" />
            {lang === "zh" ? "中文" : "EN"}
          </button>

          <button
            type="button"
            onClick={() => setShowSettings((s) => !s)}
            className={`arch-control p-1.5 cursor-pointer ${
              showSettings ? "text-[#E6B84C] border-[#E6B84C]/40" : "text-[#9AA3B2]"
            }`}
          >
            <SlidersHorizontal className="w-3.5 h-3.5" />
          </button>

          <button
            type="button"
            onClick={() => void handleRefresh()}
            className="arch-control p-1.5 text-[#9AA3B2] hover:text-[#EDF0F5] cursor-pointer"
          >
            <RefreshCw className={`w-3.5 h-3.5 ${refreshing ? "animate-spin text-[#E6B84C]" : ""}`} />
          </button>
        </div>
      </header>

      {/* Spacious Collapsible Preferences Panel */}
      {showSettings && (
        <div className="shrink-0 max-h-[58vh] overflow-y-auto px-5 py-4 border-b border-white/[0.08] bg-[#131720] space-y-4 text-[12px] shadow-[0_12px_28px_rgba(0,0,0,0.45)]">
          {/* Row 1: Taskbar layout, placement, refresh & material */}
          <div className="flex items-center justify-between gap-4 flex-wrap">
            <div className="flex items-center gap-5 flex-wrap">
              <div className="flex items-center gap-1.5 flex-wrap">
                <span className="text-[#8D97A8]" title={t.maxBarHint}>
                  {t.maxBarState}
                </span>
                {(
                  [
                    ["detailed", t.detailed],
                    ["compact", t.compact],
                    ["stacked", t.stacked],
                    ["mini", t.mini],
                    ["icon", t.iconOnly],
                    ["tray", t.trayOnly],
                  ] as const
                ).map(([val, label]) => (
                  <button
                    key={val}
                    type="button"
                    onClick={() => onUpdateConfig({ mode: val })}
                    className={`px-2.5 py-1 rounded-[4px] border cursor-pointer transition-colors ${
                      config.mode === val
                        ? "bg-[#E6B84C]/15 text-[#E6B84C] border-[#E6B84C]/40 font-semibold"
                        : "bg-[#1B202A] text-[#9AA3B2] border-white/[0.08] hover:text-[#EDF0F5]"
                    }`}
                  >
                    {label}
                  </button>
                ))}
                <span className="text-[11px] text-[#6E788A] ml-1">{t.maxBarHint}</span>
              </div>

              <div
                className={`flex items-center gap-1.5 ${
                  config.mode === "tray" ? "opacity-50" : ""
                }`}
              >
                <span className="text-[#8D97A8]">{t.placement}</span>
                {(
                  [
                    ["right", t.placeRight],
                    ["left_start", t.placeLeftStart],
                    ["left_edge", t.placeLeftEdge],
                    ["auto", t.placeAuto],
                  ] as const
                ).map(([val, label]) => (
                  <button
                    key={val}
                    type="button"
                    onClick={() => onUpdateConfig({ placement: val })}
                    className={`px-2.5 py-1 rounded-[4px] border cursor-pointer transition-colors ${
                      config.placement === val
                        ? "bg-[#E6B84C]/15 text-[#E6B84C] border-[#E6B84C]/40 font-semibold"
                        : "bg-[#1B202A] text-[#9AA3B2] border-white/[0.08] hover:text-[#EDF0F5]"
                    }`}
                  >
                    {label}
                  </button>
                ))}
              </div>

              <div className="flex items-center gap-1.5 font-mono">
                <span className="text-[#8D97A8] font-sans">{t.refreshTick}</span>
                {[1, 2, 5, 10].map((sec) => (
                  <button
                    key={sec}
                    type="button"
                    onClick={() => onUpdateConfig({ refreshSec: sec })}
                    className={`px-2.5 py-1 rounded-[4px] border cursor-pointer transition-colors ${
                      config.refreshSec === sec
                        ? "bg-[#E6B84C]/15 text-[#E6B84C] border-[#E6B84C]/40 font-semibold"
                        : "bg-[#1B202A] text-[#9AA3B2] border-white/[0.08] hover:text-[#EDF0F5]"
                    }`}
                  >
                    {sec}s
                  </button>
                ))}
              </div>

              <div className="flex items-center gap-1.5 font-mono flex-wrap">
                <span className="text-[#8D97A8] font-sans" title={t.paceWindowHint}>
                  {t.paceWindowLabel}
                </span>
                <input
                  type="number"
                  min={30}
                  max={86400}
                  step={10}
                  disabled={offline || pendingWindow !== null}
                  value={paceWindowDraft}
                  onChange={(e) => {
                    paceWindowDirtyRef.current = true;
                    setPaceWindowDraft(e.target.value);
                  }}
                  onKeyDown={(e) => {
                    if (e.key === "Enter") {
                      const v = Number(paceWindowDraft.trim());
                      if (Number.isFinite(v) && v > 0) void commitPaceWindowSec(v);
                    }
                  }}
                  title={t.paceWindowHint}
                  className="w-20 px-2 py-1 text-[11.5px] font-mono text-right bg-[#0E1014] border border-white/[0.10] rounded-[4px] text-[#E6B84C] outline-none focus:border-[#E6B84C]/60"
                />
                {pendingWindow !== null && <span>…</span>}
                {[60, 300, 900, 1800, 3600, 21600].map((sec) => (
                  <button
                    key={sec}
                    type="button"
                    disabled={offline || pendingWindow !== null}
                    onClick={() => void commitPaceWindowSec(sec)}
                    className={`px-2 py-1 rounded-[4px] border cursor-pointer transition-colors ${
                      effectivePaceWindowSec === sec
                        ? "bg-[#E6B84C]/15 text-[#E6B84C] border-[#E6B84C]/40 font-semibold"
                        : "bg-[#1B202A] text-[#9AA3B2] border-white/[0.08] hover:text-[#EDF0F5]"
                    }`}
                  >
                    {windowLabel(sec)}
                  </button>
                ))}
              </div>
            </div>

            <div className="flex items-center gap-2">
              <button
                type="button"
                onClick={handleSaveSettings}
                className="px-4 py-1.5 text-[12px] font-semibold bg-[#E6B84C] hover:bg-[#EEC665] text-[#0E1014] rounded-[4px] cursor-pointer transition-colors"
              >
                {t.save}
              </button>
              <button
                type="button"
                onClick={() => setShowSettings(false)}
                className="p-1.5 rounded-[4px] border border-white/[0.08] bg-[#1B202A] text-[#9AA3B2] hover:text-[#EDF0F5] cursor-pointer"
              >
                <X className="w-3.5 h-3.5" />
              </button>
            </div>
          </div>

          {/* Row 2: Subscription Names */}
          <div className="pt-3 border-t border-white/[0.06] grid grid-cols-1 sm:grid-cols-3 gap-3">
            <label className="flex items-center gap-2 bg-[#0E1014] border border-white/[0.08] rounded-[5px] px-3 py-1.5">
              <span className="w-2 h-2 rounded-full bg-[#4EA8DE] shrink-0" />
              <span className="text-[11px] text-[#8D97A8] shrink-0">OpenAI</span>
              <input
                value={openaiName}
                onChange={(e) => setOpenaiName(e.target.value)}
                placeholder="OpenAI Pro"
                className="flex-1 min-w-0 bg-transparent text-[12.5px] text-[#EDF0F5] outline-none"
              />
            </label>
            <label className="flex items-center gap-2 bg-[#0E1014] border border-white/[0.08] rounded-[5px] px-3 py-1.5">
              <span className="w-2 h-2 rounded-full bg-[#3DD598] shrink-0" />
              <span className="text-[11px] text-[#8D97A8] shrink-0">Google</span>
              <input
                value={googleName}
                onChange={(e) => setGoogleName(e.target.value)}
                placeholder="Google Ultra"
                className="flex-1 min-w-0 bg-transparent text-[12.5px] text-[#EDF0F5] outline-none"
              />
            </label>
            <label className="flex items-center gap-2 bg-[#0E1014] border border-white/[0.08] rounded-[5px] px-3 py-1.5">
              <span className="w-2 h-2 rounded-full bg-[#E58E52] shrink-0" />
              <span className="text-[11px] text-[#8D97A8] shrink-0">Claude</span>
              <input
                value={claudeName}
                onChange={(e) => setClaudeName(e.target.value)}
                placeholder={lang === "en" ? "Follow Google" : "留空跟随 Google"}
                className="flex-1 min-w-0 bg-transparent text-[12.5px] text-[#EDF0F5] outline-none"
              />
            </label>
          </div>

          {/* Row 3: Per-Model Auto-Detected Alias Grid */}
          <div className="pt-3 border-t border-white/[0.06] space-y-2.5">
            <div className="flex items-center justify-between gap-2">
              <span className="text-[11.5px] font-medium text-[#9AA3B2]">
                {lang === "en" ? "Model Aliases" : "模型代号"}
                <span className="ml-2 font-mono text-[11px] text-[#687182]">
                  {detectedModels.length}
                </span>
              </span>
            </div>

            <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-3 gap-2">
              {detectedModels.map((item) => {
                const dotColor =
                  item.pool === "GPT"
                    ? "#4EA8DE"
                    : item.pool === "GEM"
                      ? "#3DD598"
                      : item.pool === "CLD"
                        ? "#E58E52"
                        : "#A896F5";
                const val = aliasMapDraft[item.model] ?? "";
                return (
                  <div
                    key={item.model}
                    className="flex items-center justify-between gap-2 px-2.5 py-1.5 rounded-[5px] bg-[#0E1014] border border-white/[0.08] focus-within:border-[#E6B84C]/55"
                  >
                    <div className="flex items-center gap-2 min-w-0 flex-1">
                      <span
                        className="w-2 h-2 rounded-full shrink-0"
                        style={{ backgroundColor: dotColor }}
                      />
                      <span
                        className="text-[11.5px] font-mono text-[#D7DCE6] truncate"
                        title={item.model}
                      >
                        {item.model}
                      </span>
                    </div>
                    <div className="flex items-center gap-1 shrink-0">
                      <input
                        value={val}
                        onChange={(e) => {
                          const nextV = e.target.value;
                          setAliasMapDraft((prev) => ({
                            ...prev,
                            [item.model]: nextV,
                          }));
                        }}
                        placeholder={item.autoShort}
                        className="w-20 px-2 py-0.5 text-[11.5px] font-mono text-right bg-[#161A22] border border-white/[0.08] rounded-[4px] text-[#E6B84C] placeholder:text-[#687182] outline-none focus:border-[#E6B84C]/60"
                      />
                      {val.length > 0 && (
                        <button
                          type="button"
                          onClick={() =>
                            setAliasMapDraft((prev) => {
                              const next = { ...prev };
                              delete next[item.model];
                              return next;
                            })
                          }
                          className="p-0.5 rounded text-[#687182] hover:text-[#EDF0F5] cursor-pointer"
                          title={lang === "en" ? "Clear" : "恢复默认"}
                        >
                          <X className="w-3 h-3" />
                        </button>
                      )}
                    </div>
                  </div>
                );
              })}
            </div>
          </div>
        </div>
      )}

      {/* Main Scrollable Viewport (edge-to-edge zero-waste when trajectory is expanded!) */}
      <main
        className={`flex-1 min-h-0 ${
          activeTab === "quota" && chartExpanded
            ? "p-0 overflow-hidden flex flex-col"
            : activeTab === "quota" ? "quota-view overflow-y-auto px-3.5 py-3" : "overflow-y-auto px-3.5 py-3"
        }`}
      >
        {activeTab === "quota" && (() => {
          const codexPool = snapshot.accounts[0]?.pools[0];
          const geminiPool = snapshot.accounts[1]?.pools[0];
          const claudePool = snapshot.accounts[1]?.pools[1];
          const parseResetU = (p?: QuotaPoolData): number | null => {
            if (!p) return null;
            if (p.resetTime) {
              const ms = Date.parse(p.resetTime);
              if (Number.isFinite(ms)) return Math.floor(ms / 1000);
            }
            if (p.hoursUntilReset && p.hoursUntilReset > 0) {
              return Math.floor(nowUnix + p.hoursUntilReset * 3600);
            }
            return null;
          };

          const resetUnix = parseResetU(geminiPool) ?? parseResetU(codexPool) ?? parseResetU(claudePool);
          const cycle = cycleDomain(resetUnix, nowUnix);
          const isCycleMode = axisMode !== "unified";
          const baseFrom = isCycleMode ? cycle.from : rangeFrom;
          const baseTo = isCycleMode ? cycle.to : rangeTo;
          const faderToVal = !isCycleMode && pinEndToNow ? nowUnix : baseTo;
          // Preview a unified range without changing the cycle or its endpoints until commit.
          const chartAxisMode = previewFrom !== null || previewTo !== null ? "unified" : axisMode;
          const effFrom = previewFrom ?? baseFrom;
          const effTo = previewTo ?? faderToVal;
          const refSpan = Math.max(300, effTo - effFrom);
          const activeBucketLabel = fmtBucketLabel(chooseBucketSec(refSpan, density));

          const unifiedToolbar = (
            <div className="shrink-0 flex items-center justify-between gap-2 px-3 py-1.5 border-b border-white/[0.07] bg-[#14171E] flex-wrap font-sans text-[11.5px]">
              {/* Left: Time Axis & Range Presets */}
              <div className="flex items-center gap-1.5 flex-wrap">
                <div className="flex items-center bg-[#0E1014] border border-white/[0.08] rounded-[4px] p-0.5">
                  <button
                    type="button"
                    onClick={() => setAxisMode("reset_align")}
                    className={`px-2 py-0.5 rounded-[3px] transition-colors cursor-pointer ${
                      axisMode === "reset_align"
                        ? "bg-[#1D2129] text-[#E6B84C] font-semibold"
                        : "text-[#9AA3B2] hover:text-[#EDF0F5]"
                    }`}
                  >
                    {lang === "en" ? "Align Reset" : "对齐重置"}
                  </button>
                  <button
                    type="button"
                    onClick={() => setAxisMode("reset_split")}
                    className={`px-2 py-0.5 rounded-[3px] transition-colors cursor-pointer ${
                      axisMode === "reset_split"
                        ? "bg-[#1D2129] text-[#E6B84C] font-semibold"
                        : "text-[#9AA3B2] hover:text-[#EDF0F5]"
                    }`}
                  >
                    {lang === "en" ? "To Reset" : "到重置"}
                  </button>
                  <span className="w-[1px] h-3.5 bg-white/[0.10] mx-1" />
                  {[
                    { h: 24, label: lang === "en" ? "24h" : "近24h" },
                    { h: 6, label: "6h" },
                    { h: 3, label: "3h" },
                    { h: 72, label: "3d" },
                    { h: 168, label: "7d" },
                    { h: 0, label: t.all },
                  ].map((opt) => (
                    <button
                      key={opt.h}
                      type="button"
                      onClick={() => applyPresetHours(opt.h)}
                      className={`px-2 py-0.5 rounded-[3px] tabular-nums transition-colors cursor-pointer ${
                        axisMode === "unified" && hours === opt.h
                          ? "bg-[#1D2129] text-[#E6B84C] font-semibold"
                          : "text-[#9AA3B2] hover:text-[#EDF0F5]"
                      }`}
                    >
                      {opt.label}
                    </button>
                  ))}
                </div>
              </div>

              {/* Right: Chart Display Controls + Full-Window Toggle */}
              <div className="flex items-center gap-1.5 flex-wrap">
                <div className="flex items-center bg-[#0E1014] border border-white/[0.08] rounded-[4px] p-0.5">
                  {(
                    [
                      ["buckets", lang === "en" ? "Buckets" : "分桶"],
                      ["overlay", lang === "en" ? "Overlay" : "叠加"],
                    ] as const
                  ).map(([m, lbl]) => (
                    <button
                      key={m}
                      type="button"
                      onClick={() => setViewMode(m)}
                      className={`px-2 py-0.5 rounded-[3px] cursor-pointer transition-colors ${
                        viewMode === m
                          ? "bg-[#1D2129] text-[#E6B84C] font-semibold"
                          : "text-[#9AA3B2] hover:text-[#EDF0F5]"
                      }`}
                    >
                      {lbl}
                    </button>
                  ))}
                </div>

                {viewMode === "buckets" && (
                  <div className="flex items-center bg-[#0E1014] border border-white/[0.08] rounded-[4px] p-0.5">
                    {(
                      [
                        ["ultra", lang === "en" ? "Ultra" : "极细"],
                        ["fine", lang === "en" ? "Fine" : "细桶"],
                        ["std", lang === "en" ? "Std" : "标准"],
                      ] as const
                    ).map(([d, lbl]) => (
                      <button
                        key={d}
                        type="button"
                        onClick={() => setDensity(d)}
                        className={`px-2 py-0.5 rounded-[3px] cursor-pointer transition-colors ${
                          density === d
                            ? "bg-[#1D2129] text-[#EDF0F5] font-semibold"
                            : "text-[#8A94A6] hover:text-[#D7DCE6]"
                        }`}
                      >
                        {lbl}
                      </button>
                    ))}
                    <span className="px-1.5 font-mono text-[11px] text-[#E6B84C] tabular-nums">
                      {activeBucketLabel}
                    </span>
                  </div>
                )}

                <button
                  type="button"
                  onClick={() => setShow5h((v) => !v)}
                  className={`px-2 py-0.5 rounded-[4px] border cursor-pointer transition-colors tabular-nums ${
                    show5h
                      ? "bg-[#3DD598]/15 text-[#7CE5BA] border-[#3DD598]/35 font-semibold"
                      : "bg-[#0E1014] text-[#9AA3B2] border-white/[0.08] hover:text-[#EDF0F5]"
                  }`}
                >
                  5h
                </button>

                <button
                  type="button"
                  onClick={() => setAutoZoom((z) => !z)}
                  className={`px-2 py-0.5 rounded-[4px] border cursor-pointer transition-colors ${
                    autoZoom
                      ? "bg-[#E6B84C]/15 text-[#E6B84C] border-[#E6B84C]/40 font-semibold"
                      : "bg-[#0E1014] text-[#9AA3B2] border-white/[0.08] hover:text-[#EDF0F5]"
                  }`}
                >
                  {autoZoom ? t.yAxisAuto : t.yAxisFull}
                </button>

                <button
                  type="button"
                  onClick={() => setChartExpanded((v) => !v)}
                  className={`inline-flex items-center gap-1 px-2.5 py-0.5 rounded-[4px] border cursor-pointer transition-colors font-medium ${
                    chartExpanded
                      ? "bg-[#E6B84C]/16 text-[#E6B84C] border-[#E6B84C]/45"
                      : "bg-[#1D2129] text-[#EDF0F5] border-white/[0.10] hover:border-white/[0.20]"
                  }`}
                >
                  {chartExpanded ? (
                    <Minimize2 className="w-3 h-3" />
                  ) : (
                    <Maximize2 className="w-3 h-3" />
                  )}
                  {chartExpanded
                    ? lang === "en"
                      ? "Restore"
                      : "还原"
                    : lang === "en"
                      ? "Full"
                      : "全窗"}
                </button>
              </div>
            </div>
          );

          const trajectoryContent = (
            <div
              className={`flex-1 min-h-0 flex flex-col ${
                chartExpanded ? "p-2 gap-1.5" : "p-2.5 gap-2"
              }`}
            >
              {/* Dual Parallel Diamond-Knurled Linear Time Faders */}
              <div
                className={`grid grid-cols-1 lg:grid-cols-2 gap-2.5 pb-1 border-b border-white/[0.06] shrink-0 transition-opacity ${
                  axisMode !== "unified" ? "opacity-85 hover:opacity-100" : ""
                }`}
              >
                <VectorKnurledTimeFader
                  roleLabel="起"
                  valueUnix={baseFrom}
                  otherUnix={faderToVal}
                  maxUnix={faderToVal - 300}
                  onChangeUnix={(next) => {
                    const nextFrom = Math.min(next, baseTo - 300);
                    const now = Math.floor(Date.now() / 1000);
                    setAxisMode("unified");
                    setHours(-1);
                    setHistoryFetchHours((prev) =>
                      prev === 0 || nextFrom < now - 165 * 3600 ? 0 : prev
                    );
                    if (isCycleMode) {
                      setRangeTo(baseTo);
                      setPinEndToNow(false);
                    }
                    setRangeFrom(nextFrom);
                  }}
                  onPreviewUnix={(p) => {
                    setPreviewFrom(p !== null ? Math.min(p, baseTo - 300) : null);
                  }}
                  anchorBadge={
                    isCycleMode
                      ? lang === "en"
                        ? "CYCLE 0"
                        : "周期起"
                      : undefined
                  }
                  minuteStep={10}
                  lang={lang}
                />
                <VectorKnurledTimeFader
                  roleLabel="止"
                  valueUnix={faderToVal}
                  otherUnix={baseFrom}
                  minUnix={baseFrom + 300}
                  onChangeUnix={(next) => {
                    const clamped = Math.max(next, baseFrom + 300);
                    const now = Math.floor(Date.now() / 1000);
                    setAxisMode("unified");
                    setHours(-1);
                    if (isCycleMode) {
                      setRangeFrom(baseFrom);
                    }
                    setPinEndToNow(Math.abs(clamped - now) < 90);
                    setRangeTo(clamped);
                  }}
                  onPreviewUnix={(p) => {
                    setPreviewTo(p !== null ? Math.max(p, baseFrom + 300) : null);
                  }}
                  anchorBadge={
                    isCycleMode
                      ? lang === "en"
                        ? "RESET"
                        : "重置止"
                      : pinEndToNow
                        ? lang === "en"
                          ? "NOW"
                          : "现在"
                        : undefined
                  }
                  minuteStep={10}
                  lang={lang}
                />
              </div>

              <QuotaChart
                series={history?.series ?? []}
                historyCodexStateRev={history?.codexStateRev ?? null}
                historyCodexCreditsMode={history?.codexCreditsMode ?? null}
                historyCodexCredits={history?.codexCredits ?? null}
                bucketEvents={history?.bucketEvents ?? []}
                axisMode={chartAxisMode}
                viewMode={viewMode}
                density={density}
                autoZoom={autoZoom}
                show5h={show5h}
                rangeFrom={effFrom}
                rangeTo={effTo}
                nowUnix={nowUnix}
                onZoomRange={handleChartZoom}
                pools={chartPools}
                modelAliases={config.modelAliases}
                lang={lang}
              />
            </div>
          );

          if (chartExpanded) {
            return (
              <div className="flex-1 min-h-0 flex flex-col bg-[#12151B]">
                <ResetBanner snapshot={snapshot} lang={lang} />
                {unifiedToolbar}
                {trajectoryContent}
              </div>
            );
          }

          return (
          <div className="quota-stack flex flex-col gap-3">
            <ResetBanner snapshot={snapshot} lang={lang} />
            <div className="grid grid-cols-1 md:grid-cols-3 gap-2.5 shrink-0">
              {allPools.map(({ account, pool }) => (
                <KpiPoolCard windowSec={effectivePaceWindowSec} key={pool.id} account={account} pool={pool} t={t} />
              ))}
            </div>

            <div className="quota-chart arch-panel overflow-hidden h-[calc(100vh-268px)] min-h-[450px] flex flex-col">
              {unifiedToolbar}
              {trajectoryContent}
            </div>

            {!chartExpanded && (
              <div className="quota-activity grid grid-cols-1 lg:grid-cols-12 gap-3">
                <ArchPanel
                  title={t.flights}
                  className="lg:col-span-4"
                  right={
                    <span
                      className={`text-[11px] font-mono tabular-nums ${
                        snapshot.activeFlights.length > 0 ? "text-[#E6B84C]" : "text-[#687182]"
                      }`}
                    >
                      {snapshot.activeFlights.length}
                    </span>
                  }
                  bodyClassName="p-3"
                >
                  {snapshot.activeFlights.length === 0 ? (
                    <div className="py-8 text-center text-[12px] text-[#687182]">
                      {t.noActiveThreads}
                    </div>
                  ) : (
                    <div className="space-y-1.5">
                      {snapshot.activeFlights.map((fl) => (
                        <div
                          key={fl.flight_id}
                          className="flex items-center justify-between gap-2 px-3 py-2 rounded-[4px] bg-[#101318] border border-white/[0.06] text-[12px]"
                        >
                          <div className="flex items-center gap-2 min-w-0">
                            <span className="w-1.5 h-1.5 rounded-full bg-[#E6B84C] animate-live-dot shrink-0" />
                            <span className="font-mono text-[#EDF0F5] truncate">
                              {shortModel(fl.model)}
                            </span>
                            {fl.peer_id && (
                              <span className="text-[10.5px] px-1.5 py-0.5 rounded-[3px] bg-[#1D2129] text-[#A896F5]">
                                {fl.peer_id}
                              </span>
                            )}
                          </div>
                          <span className="font-mono text-[#9AA3B2] tabular-nums shrink-0">
                            {Math.round(fl.elapsed_sec)}s
                          </span>
                        </div>
                      ))}
                    </div>
                  )}
                </ArchPanel>

                <ArchPanel
                  title={t.debitLedger}
                  className="lg:col-span-8"
                  bodyClassName="p-0"
                >
                  <div className="max-h-[220px] overflow-y-auto">
                    <table className="w-full text-[12px] tabular-nums">
                      <thead className="sticky top-0 text-[11px] text-[#7D8799] border-b border-white/[0.06] bg-[#12151B]">
                        <tr>
                          <th className="text-left font-medium px-4 py-2">{t.colTime}</th>
                          <th className="text-left font-medium px-3 py-2">{t.colPool}</th>
                          <th className="text-left font-medium px-3 py-2">{t.colModel}</th>
                          <th className="text-right font-medium px-3 py-2">{t.colDeltaPct}</th>
                          <th className="text-right font-medium px-3 py-2">{t.colEout}</th>
                          <th className="text-right font-medium px-4 py-2">{t.colDuration}</th>
                        </tr>
                      </thead>
                      <tbody className="divide-y divide-white/[0.05] font-mono">
                        {(history?.recentDebits ?? []).slice(0, 24).map((d, i) => (
                          <tr key={`${d.t}-${i}`} className="hover:bg-white/[0.025]">
                            <td className="px-4 py-2 text-[#7D8799]">{fmtClockTime(d.ts, d.t)}</td>
                            <td className="px-3 py-2 text-[#9AA3B2]">{d.channel}</td>
                            <td className="px-3 py-2 text-[#EDF0F5]">{shortModel(d.model)}</td>
                            <td className="px-3 py-2 text-right text-[#E6B84C]">
                              -{(d.deltaBp / 100).toFixed(3)}%
                            </td>
                            <td className="px-3 py-2 text-right text-[#C6CEDD]">
                              {d.equivOutTokens > 0
                                ? `${(d.equivOutTokens / 1000).toFixed(1)}k`
                                : "—"}
                            </td>
                            <td className="px-4 py-2 text-right text-[#7D8799]">
                              {d.elapsedSec.toFixed(1)}s
                            </td>
                          </tr>
                        ))}
                      </tbody>
                    </table>
                  </div>
                </ArchPanel>
              </div>
            )}
          </div>
          );
        })()}

        {activeTab !== "quota" && !nodeTelemetry && (
          <ArchPanel bodyClassName="py-12 text-center text-[12.5px] text-[#7D8799]">
            {t.waitingNodeEngine}
          </ArchPanel>
        )}

        {activeTab === "mesh" && nodeTelemetry && (
          <MeshTransferPage
            telemetry={nodeTelemetry}
            t={t}
            onUpdateNodeConfig={handleUpdateNodeConfig}
            onUpsertLink={handleUpsertLink}
            onDeleteLink={handleDeleteLink}
          />
        )}

        {activeTab === "engine" && nodeTelemetry && (
          <EngineStoragePage
            telemetry={nodeTelemetry}
            t={t}
            onCompactArchive={handleCompactArchive}
          />
        )}
      </main>

      {/* Honest Dark-Cockpit Footer Bar (P1-26: never shows fake green dot or fake version when offline!) */}
      <footer className="shrink-0 h-[30px] px-5 border-t border-white/[0.06] bg-[#101318] flex items-center justify-between text-[11px] font-mono text-[#7D8799] tabular-nums">
        <div className="flex items-center gap-4 min-w-0">
          {snapshot.source !== "none" && nodeTelemetry && pollError === null ? (
            <>
              <span className="inline-flex items-center gap-1.5 text-[#9AA3B2]">
                <span className="w-1.5 h-1.5 rounded-full bg-[#3DD598]" />
                {nodeTelemetry.node.display_name}
              </span>
              <span>{(activeTab === "quota" ? snapshot.transport : nodeTelemetry.transport) === "HTTP" ? "HTTP" : t.ipcZeroPort}</span>
              {nodeError && <span role="alert" className="truncate text-[#E58E52]" title={nodeError}>{nodeError}</span>}
              <span>
                {onlineLinksCount}/{totalLinksCount} {t.online}
              </span>
            </>
          ) : (
            <span role="alert" className="inline-flex items-center gap-1.5 text-[#E58E52] truncate">
              <span className="w-1.5 h-1.5 rounded-full bg-[#E58E52] shrink-0" />
              {t.offline}
              {(pollError || snapshot.error || nodeError) && ` · ${pollError || snapshot.error || nodeError}`}
            </span>
          )}
        </div>
        <div className="flex items-center gap-4 shrink-0">
          <span>{nodeTelemetry?.node.e2ee_cipher ?? "—"}</span>
          <span>{nodeTelemetry ? `v${nodeTelemetry.node.version}` : "—"}</span>
        </div>
      </footer>
    </div>
  );
};
