import { ResetBanner } from "./ResetBanner";
import { visualStyle } from "../telemetryState";
import React, { useEffect, useState } from "react";
import {
  Activity,
  Clock,
  Layers,
  Maximize2,
  PanelBottomClose,
  PanelBottomOpen,
  RefreshCw,
  SlidersHorizontal,
} from "lucide-react";
import type { QuotaPoolData, TaskbarMaxMode, TelemetrySnapshot, UserConfig } from "../types";
import { Sparkline } from "./Sparkline";
import { mergeModelCounts, resolveModelAlias } from "../modelAliases";
import { useI18n, type I18nDict } from "../i18n";
import { cycleVisibleBarMode } from "../taskbarLayout";
import {
  CREDITS_PALETTE,
  fmtCreditsHero,
  fmtCreditsRate,
  fmtCreditsRateSummary,
  isPoolCreditsMode,
} from "../creditsFormat";

interface FlyoutPanelProps {
  snapshot: TelemetrySnapshot;
  config: UserConfig;
  onRefresh: () => Promise<void>;
  onOpenDashboard: () => void;
  onUpdateConfig: (patch: Partial<UserConfig>) => void;
  onHide: () => void;
}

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

function fmtPaceBadge(pool: QuotaPoolData, t: I18nDict): { text: string; tone: string } | null {
  const creditsMode = isPoolCreditsMode(pool);
  const p = creditsMode ? pool.creditsPaceRatio : pool.paceRatio;
  if (p === null || p === undefined) return null;
  if (p <= 0.95) {
    return {
      text: `${t.paceLabel} ${p.toFixed(2)}x · ${t.paceSafe}`,
      tone: "text-emerald-300 bg-emerald-500/15 border-emerald-500/30",
    };
  }
  const etaHours = creditsMode ? pool.creditsEtaHours : pool.etaExhaustHours;
  const eta =
    etaHours && etaHours > 0
      ? etaHours < 1
        ? ` · ${t.paceEtaPrefix}${Math.max(1, Math.round(etaHours * 60))}${t.paceEtaSuffix.replace("h", "m")}`
        : etaHours < 10
          ? ` · ${t.paceEtaPrefix}${etaHours.toFixed(1)}${t.paceEtaSuffix}`
          : ` · ${t.paceEtaPrefix}${Math.round(etaHours)}${t.paceEtaSuffix}`
      : "";
  if (p <= 1.35) {
    return {
      text: `${t.paceLabel} ${p.toFixed(2)}x${eta}`,
      tone: "text-amber-200 bg-amber-500/15 border-amber-500/30",
    };
  }
  return {
    text: `${t.paceLabel} ${p.toFixed(2)}x${eta}`,
    tone: "text-rose-300 bg-rose-500/15 border-rose-500/30",
  };
}

const PoolRow: React.FC<{ pool: QuotaPoolData; withDivider?: boolean; t: I18nDict }> = ({
  pool,
  withDivider = false,
  t,
}) => {
  const creditsMode = isPoolCreditsMode(pool);
  const bgBase = creditsMode ? CREDITS_PALETTE.bgBase : pool.bgBase;
  const bgFill = creditsMode ? CREDITS_PALETTE.bgFill : pool.bgFill;
  const edgeColor = creditsMode ? CREDITS_PALETTE.edgeColor : pool.edgeColor;
  const accent = creditsMode ? CREDITS_PALETTE.accent : pool.accent;
  const rem = creditsMode
    ? (pool.credits ?? 0) > 0
      ? 100
      : 0
    : pool.remPct !== null && pool.remPct !== undefined
      ? Math.max(0, Math.min(100, pool.remPct))
      : 0;
  const verdict = fmtPaceBadge(pool, t);
  const liveRate = creditsMode ? (pool.creditsRateLive ?? 0) : (pool.rateLive ?? 0);
  const rateThreshold = creditsMode ? 0.05 : 0.005;

  return (
    <div
      className={`relative overflow-hidden p-2.5 ${
        withDivider ? "border-t border-white/[0.10]" : ""
      }`}
      style={{ backgroundColor: bgBase }}
    >
      {/* Subtle feathered left -> right background fill consistent with taskbar bar */}
      <div
        className="absolute inset-y-0 left-0 pointer-events-none transition-[width] duration-150"
        style={{
          width: `${Math.min(100, rem + 4)}%`,
          background:
            rem >= 98
              ? creditsMode
                ? `linear-gradient(90deg, ${bgFill}D8 0%, ${bgFill}A8 75%, ${edgeColor}55 100%)`
                : `linear-gradient(90deg, ${bgFill} 0%, ${bgFill} 100%)`
              : `linear-gradient(90deg, ${bgFill} 0%, ${bgFill} calc(100% - 28px), ${edgeColor}30 calc(100% - 10px), transparent 100%)`,
          opacity: 0.72,
        }}
      />
      <div
        className="absolute inset-0 pointer-events-none"
        style={{
          background:
            "linear-gradient(180deg, rgba(255,255,255,0.06) 0%, transparent 45%, rgba(0,0,0,0.12) 100%)",
        }}
      />

      <div className="relative z-10 flex items-center justify-between gap-2">
        <div className="min-w-0">
          <div className="flex items-center gap-1.5 flex-wrap">
            <span className="text-[11.5px] font-semibold text-[#E8EEF8] text-crisp">
              {pool.label}
            </span>
            <span className={`text-[16.5px] font-bold tabular-nums leading-none text-crisp ${creditsMode ? "text-amber-200" : "text-white"}`}>
              {creditsMode
                ? fmtCreditsHero(pool.credits)
                : pool.remPct !== null && pool.remPct !== undefined
                  ? `${pool.remPct.toFixed(2)}%`
                  : "--.--%"}
            </span>
            {creditsMode ? (
              <span className="text-[9.5px] tabular-nums text-amber-200 bg-amber-500/15 px-1 py-0.5 rounded-[3px] border border-amber-400/30">
                {t.weeklyExhausted}
              </span>
            ) : (
              pool.subIntPct !== null &&
              pool.subIntPct !== undefined && (
                <span className="text-[9.5px] tabular-nums text-[#B4C0D6] bg-black/30 px-1 py-0.5 rounded-[3px] border border-white/[0.08]">
                  {t.serverShort} {pool.subIntPct.toFixed(0)}%
                </span>
              )
            )}
            {pool.window5hPct !== null && pool.window5hPct !== undefined && (
              <span className="text-[9.5px] tabular-nums text-cyan-200 bg-cyan-500/15 px-1 py-0.5 rounded-[3px] border border-cyan-400/25">
                5h {pool.window5hPct.toFixed(1)}%
              </span>
            )}
            {verdict && (
              <span
                className={`text-[9.5px] font-semibold tabular-nums px-1 py-0.5 rounded-[3px] border ${verdict.tone}`}
              >
                {verdict.text}
              </span>
            )}
          </div>

          <div className="flex items-center gap-2 mt-1.5 text-[10px] tabular-nums text-[#C4CFE2] text-crisp flex-wrap">
            <span>
              {creditsMode ? t.creditsBurnLabel : t.localLabel}{" "}
              {liveRate >= rateThreshold ? (
                <strong className={`font-semibold ${creditsMode ? "text-amber-200" : "text-cyan-200"}`}>
                  {creditsMode ? fmtCreditsRate(liveRate, true) : `-${liveRate.toFixed(2)}%/h`}
                </strong>
              ) : pool.inFlight || (creditsMode && pool.peerInFlight) ? (
                <strong className="font-semibold text-cyan-300 animate-live-dot">
                  {t.pendingCheckout}
                </strong>
              ) : (
                <strong className="font-semibold text-white">
                  {creditsMode ? "0cr/h" : "0.00%/h"}
                </strong>
              )}
            </span>
            {creditsMode ? (
              pool.peerInFlight && (
                <span className="text-violet-300">
                  {t.remoteLabel} <strong className="font-semibold">☁</strong>
                </span>
              )
            ) : (
              ((pool.rateRemote ?? 0) >= 0.005 || pool.peerInFlight) && (
                <span className="text-violet-300">
                  {t.remoteLabel}{" "}
                  <strong className="font-semibold">
                    {(pool.rateRemote ?? 0) >= 0.005
                      ? `☁-${(pool.rateRemote ?? 0).toFixed(2)}%/h`
                      : "☁···"}
                  </strong>
                </span>
              )
            )}
            {creditsMode ? (
              <>
                {pool.creditsRate1h !== null && pool.creditsRate1h !== undefined && (
                  <span>
                    1h <strong className="text-[#E6ECF8]">{fmtCreditsRateSummary(pool.creditsRate1h)}</strong>
                  </span>
                )}
                {pool.creditsRate6h !== null && pool.creditsRate6h !== undefined && (
                  <span>
                    6h <strong className="text-[#E6ECF8]">{fmtCreditsRateSummary(pool.creditsRate6h)}</strong>
                  </span>
                )}
              </>
            ) : (
              <>
                {pool.rate1h !== null && pool.rate1h !== undefined && (
                  <span>
                    1h <strong className="text-[#E6ECF8]">{pool.rate1h.toFixed(2)}</strong>
                  </span>
                )}
                {pool.rate6h !== null && pool.rate6h !== undefined && (
                  <span>
                    6h <strong className="text-[#E6ECF8]">{pool.rate6h.toFixed(2)}</strong>
                  </span>
                )}
              </>
            )}
            <span className="inline-flex items-center gap-1 text-[#AEBBD2]">
              <Clock className="w-2.5 h-2.5 opacity-80" />
              {fmtResetFull(pool.hoursUntilReset, t)}
            </span>
          </div>
        </div>

        <Sparkline points={pool.sparkline} color={accent} width={76} height={26} />
      </div>
    </div>
  );
};

export const FlyoutPanel: React.FC<FlyoutPanelProps> = ({
  snapshot,
  config,
  onRefresh,
  onOpenDashboard,
  onUpdateConfig,
  onHide,
}) => {
  const { lang, t } = useI18n(config.lang);
  const [refreshing, setRefreshing] = useState(false);
  const [showSettings, setShowSettings] = useState(false);
  const [draftOpenai, setDraftOpenai] = useState(config.openaiName);
  const [draftGoogle, setDraftGoogle] = useState(config.googleName);
  const [draftClaude, setDraftClaude] = useState(config.claudeName ?? "");

  useEffect(() => {
    setDraftOpenai(config.openaiName);
    setDraftGoogle(config.googleName);
    setDraftClaude(config.claudeName ?? "");
  }, [config.openaiName, config.googleName, config.claudeName]);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") onHide();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onHide]);

  const handleRefresh = async () => {
    if (refreshing) return;
    setRefreshing(true);
    try {
      await onRefresh();
    } finally {
      setRefreshing(false);
    }
  };

  const patchConfig = (partial: Partial<UserConfig>) => {
    onUpdateConfig(partial);
  };

  const modeLabels: Record<TaskbarMaxMode, string> = {
    detailed: t.detailed,
    compact: t.compact,
    stacked: t.stacked,
    mini: t.mini,
    icon: t.iconOnly,
    tray: t.trayOnly,
  };
  const isTrayOnly = config.mode === "tray";

  const isAcrylic = config.material === "acrylic";
  const lastSec = snapshot.fetchedAtMs
    ? new Date(snapshot.fetchedAtMs).toTimeString().slice(0, 8)
    : "--:--:--";

  return (
    <div
      className={`w-full h-full overflow-hidden ${
        isAcrylic ? "bg-[#0D1016]/76" : "bg-[#0D1016]"
      }`}
    >
      {/* Zero-remount, zero-jitter sharp upward extension flush with taskbar master card */}
      <div className="w-full h-full flex flex-col border-t border-x border-[#3B82F6]/65 border-b-0">
        {/* Top Control Bar (compact-friendly for 436px / 348px) */}
        <div className="flex items-center justify-between px-2.5 py-2 border-b border-white/[0.10] bg-[#121620]/90 shrink-0 gap-1.5">
          <div className="flex items-center gap-1.5 min-w-0">
            <span className="text-[11.5px] font-bold tracking-wider text-[#F2F5FA] shrink-0">
              QUOTA
            </span>
            <span
              className={`inline-flex items-center gap-1 text-[9.5px] font-semibold px-1.5 py-0.5 rounded-[3px] tabular-nums truncate ${
                snapshot.source === "live_mem"
                  ? "text-emerald-300 bg-emerald-500/15"
                  : "text-amber-300 bg-amber-500/15"
              }`}
              title={`最后同步 ${lastSec}`}
            >
              <span className="w-1.5 h-1.5 rounded-full bg-current animate-live-dot shrink-0" />
              {snapshot.source === "live_mem" ? `${config.refreshSec}s · ${lastSec}` : t.offline}
            </span>
          </div>

          <div className="flex items-center gap-1 shrink-0">
            <button
              type="button"
              onClick={() => patchConfig({ mode: cycleVisibleBarMode(config.mode) })}
              title={t.maxBarHint}
              className="px-1.5 py-1 text-[10px] font-semibold rounded-[4px] text-[#CBD4E6] hover:text-white bg-white/[0.05] hover:bg-white/[0.10] border border-white/[0.10] cursor-pointer"
            >
              {modeLabels[config.mode] ?? t.detailed}
            </button>

            <button
              type="button"
              onClick={() => patchConfig({ mode: isTrayOnly ? "detailed" : "tray" })}
              title={isTrayOnly ? t.restoreBar : t.hideToTray}
              className={`p-1 rounded-[4px] border cursor-pointer ${
                isTrayOnly
                  ? "text-amber-300 bg-amber-500/15 border-amber-400/40 hover:bg-amber-500/25"
                  : "text-[#A8B2C8] hover:text-white bg-white/[0.04] hover:bg-white/[0.09] border-white/[0.10]"
              }`}
            >
              {isTrayOnly ? (
                <PanelBottomOpen className="w-3.5 h-3.5" />
              ) : (
                <PanelBottomClose className="w-3.5 h-3.5" />
              )}
            </button>

            <button
              type="button"
              onClick={() =>
                patchConfig({ material: isAcrylic ? "solid" : "acrylic" })
              }
              className="inline-flex items-center gap-1 px-1.5 py-1 text-[10px] font-medium rounded-[4px] text-[#A8B2C8] hover:text-white bg-white/[0.04] hover:bg-white/[0.09] border border-white/[0.10] cursor-pointer"
            >
              <Layers className="w-3 h-3" />
              {isAcrylic ? t.glass : t.solid}
            </button>

            <button
              type="button"
              onClick={() => setShowSettings((v) => !v)}
              title="自定义账户名 / 位置 / 刷新周期"
              className={`p-1 rounded-[4px] border cursor-pointer ${
                showSettings
                  ? "text-white bg-[#2563EB]/30 border-[#3B82F6]/60"
                  : "text-[#A8B2C8] hover:text-white bg-white/[0.04] hover:bg-white/[0.09] border-white/[0.10]"
              }`}
            >
              <SlidersHorizontal className="w-3.5 h-3.5" />
            </button>

            <button
              type="button"
              onClick={handleRefresh}
              title="立即触发远端对账刷新"
              className="p-1 rounded-[4px] text-[#A8B2C8] hover:text-white bg-white/[0.04] hover:bg-white/[0.09] border border-white/[0.10] cursor-pointer"
            >
              <RefreshCw className={`w-3.5 h-3.5 ${refreshing ? "animate-spin" : ""}`} />
            </button>

            <button
              type="button"
              onClick={onOpenDashboard}
              title="打开全 Tauri 原生完整额度仪表盘"
              className="inline-flex items-center gap-1 px-2 py-1 rounded-[4px] text-[10.5px] font-semibold text-white bg-[#2563EB] hover:bg-[#1D4ED8] cursor-pointer"
            >
              <Maximize2 className="w-3 h-3" />
              <span>{t.dashboard}</span>
            </button>
          </div>
        </div>

        {/* Collapsible Inline Settings Drawer */}
        {showSettings && (
          <div className="px-3 py-2.5 border-b border-white/[0.10] bg-[#141925] space-y-2 text-[11px] shrink-0 max-h-[60vh] overflow-y-auto">
            <div className="flex gap-1">
              {(["card", "text"] as const).map(style => (
                <button key={style} aria-pressed={visualStyle(config.visualStyle) === style}
                  onClick={() => patchConfig({ visualStyle: style })}
                  className="flex-1 rounded border border-white/10 py-1 cursor-pointer text-slate-300 aria-pressed:bg-blue-600 aria-pressed:text-white">
                  {style === "text" ? t.ecoText : t.classicCard}
                </button>
              ))}
            </div>
            <div className="space-y-1">
              <div className="flex items-center justify-between gap-2">
                <span className="text-[#9AA5BC] shrink-0">{t.maxBarState}</span>
                <span className="text-[9.5px] text-[#6E7B94] truncate">{t.maxBarHint}</span>
              </div>
              <div className="flex items-center gap-1 flex-wrap">
                {(
                  [
                    ["detailed", t.detailed],
                    ["compact", t.compact],
                    ["stacked", t.stacked],
                    ["mini", t.mini],
                    ["icon", t.iconOnly],
                    ["tray", t.trayOnly],
                  ] as const
                ).map(([val, lbl]) => (
                  <button
                    key={val}
                    type="button"
                    onClick={() => patchConfig({ mode: val })}
                    className={`px-2 py-0.5 rounded-[3px] border cursor-pointer ${
                      config.mode === val
                        ? val === "tray"
                          ? "bg-amber-600 text-white border-amber-400"
                          : "bg-[#2563EB] text-white border-[#3B82F6]"
                        : "bg-white/[0.04] text-[#A8B2C8] border-white/[0.10] hover:text-white"
                    }`}
                  >
                    {lbl}
                  </button>
                ))}
              </div>
            </div>

            <div className={`flex items-center justify-between gap-2 ${isTrayOnly ? "opacity-55" : ""}`}>
              <span className="text-[#9AA5BC]">{t.placement}</span>
              <div className="flex items-center gap-1">
                {(
                  [
                    ["right", t.placeRight],
                    ["left_start", t.placeLeftStart],
                    ["left_edge", t.placeLeftEdge],
                    ["auto", t.placeAuto],
                  ] as const
                ).map(([val, lbl]) => (
                  <button
                    key={val}
                    type="button"
                    onClick={() => patchConfig({ placement: val })}
                    className={`px-2 py-0.5 rounded-[3px] border cursor-pointer ${
                      config.placement === val
                        ? "bg-[#2563EB] text-white border-[#3B82F6]"
                        : "bg-white/[0.04] text-[#A8B2C8] border-white/[0.10] hover:text-white"
                    }`}
                  >
                    {lbl}
                  </button>
                ))}
              </div>
            </div>

            <div className="flex items-center justify-between gap-2">
              <span className="text-[#9AA5BC]">{t.refreshTick}</span>
              <div className="flex items-center gap-1">
                {[1, 2, 5, 10].map((sec) => (
                  <button
                    key={sec}
                    type="button"
                    onClick={() => patchConfig({ refreshSec: sec })}
                    className={`px-2 py-0.5 rounded-[3px] border tabular-nums cursor-pointer ${
                      config.refreshSec === sec
                        ? "bg-[#2563EB] text-white border-[#3B82F6]"
                        : "bg-white/[0.04] text-[#A8B2C8] border-white/[0.10] hover:text-white"
                    }`}
                  >
                    {sec}s
                  </button>
                ))}
              </div>
            </div>

            <div className="flex items-center justify-between gap-2">
              <span className="text-[#9AA5BC]">{t.peerProtocol}</span>
              <div className="flex items-center gap-1">
                {(
                  [
                    ["low_bw", t.modeLowBw],
                    ["realtime", t.modeRealtime],
                    ["eco", t.modeEco],
                  ] as const
                ).map(([val, lbl]) => (
                  <button
                    key={val}
                    type="button"
                    onClick={() => patchConfig({ peerSyncMode: val })}
                    className={`px-2 py-0.5 rounded-[3px] border cursor-pointer ${
                      (config.peerSyncMode || "low_bw") === val
                        ? "bg-violet-600 text-white border-violet-400"
                        : "bg-white/[0.04] text-[#A8B2C8] border-white/[0.10] hover:text-white"
                    }`}
                  >
                    {lbl}
                  </button>
                ))}
              </div>
            </div>

            <div className="flex items-center justify-between gap-2">
              <span className="text-[#9AA5BC]">{t.language}</span>
              <div className="flex items-center gap-1">
                {(
                  [
                    ["zh", "中文"],
                    ["en", "EN"],
                  ] as const
                ).map(([val, lbl]) => (
                  <button
                    key={val}
                    type="button"
                    onClick={() => patchConfig({ lang: val })}
                    className={`px-2 py-0.5 rounded-[3px] border cursor-pointer ${
                      lang === val
                        ? "bg-[#2563EB] text-white border-[#3B82F6]"
                        : "bg-white/[0.04] text-[#A8B2C8] border-white/[0.10] hover:text-white"
                    }`}
                  >
                    {lbl}
                  </button>
                ))}
              </div>
            </div>

            {snapshot.peers && snapshot.peers.length > 0 && (
              <div className="flex items-center gap-1.5 flex-wrap pt-0.5 text-[10px]">
                <span className="text-[#8E9BB4]">{t.linkedPeers}:</span>
                {snapshot.peers.map((p) => (
                  <span
                    key={p.peerId}
                    className={`inline-flex items-center gap-1 px-1.5 py-0.5 rounded-[3px] border tabular-nums ${
                      p.online
                        ? "bg-violet-500/15 border-violet-400/30 text-violet-200"
                        : "bg-white/[0.04] border-white/[0.08] text-[#7D899F]"
                    }`}
                  >
                    <span
                      className={`w-1.5 h-1.5 rounded-full ${
                        p.online ? "bg-violet-400" : "bg-[#606B80]"
                      }`}
                    />
                    {p.peerId} ({p.rxPackets}{t.pktsUnit} · {(p.rxBytes / 1024).toFixed(1)}KB)
                  </span>
                ))}
              </div>
            )}

            <div className="flex items-center gap-1.5 pt-0.5">
              <input
                type="text"
                value={draftOpenai}
                onChange={(e) => setDraftOpenai(e.target.value)}
                onBlur={() => patchConfig({ openaiName: draftOpenai })}
                placeholder="OpenAI 名称"
                className="flex-1 min-w-0 px-2 py-1 rounded-[3px] bg-[#0D1016] border border-white/[0.14] text-[#F2F5FA] outline-none focus:border-[#3B82F6]"
              />
              <input
                type="text"
                value={draftGoogle}
                onChange={(e) => setDraftGoogle(e.target.value)}
                onBlur={() => patchConfig({ googleName: draftGoogle })}
                placeholder="Google 名称"
                className="flex-1 min-w-0 px-2 py-1 rounded-[3px] bg-[#0D1016] border border-white/[0.14] text-[#F2F5FA] outline-none focus:border-[#3B82F6]"
              />
              <input
                type="text"
                value={draftClaude}
                onChange={(e) => setDraftClaude(e.target.value)}
                onBlur={() => patchConfig({ claudeName: draftClaude })}
                placeholder="Claude (留空随Google)"
                className="flex-1 min-w-0 px-2 py-1 rounded-[3px] bg-[#0D1016] border border-white/[0.14] text-[#F2F5FA] outline-none focus:border-[#3B82F6]"
              />
              <button
                type="button"
                onClick={() =>
                  patchConfig({
                    openaiName: draftOpenai,
                    googleName: draftGoogle,
                    claudeName: draftClaude,
                  })
                }
                className="px-2.5 py-1 rounded-[3px] bg-white/[0.08] hover:bg-white/[0.15] text-white border border-white/[0.14] cursor-pointer shrink-0"
              >
                {t.save}
              </button>
            </div>
          </div>
        )}

        {/* Account Cards Body */}
        <div className="flex-1 overflow-y-auto p-2.5 space-y-2.5">
          <ResetBanner snapshot={snapshot} lang={lang} />
          {snapshot.accounts.map((acc) => (
            <div
              key={acc.id}
              className="rounded-[8px] overflow-hidden border border-white/[0.12] bg-[#121620]"
              style={{ boxShadow: "inset 0 1px 0 rgba(255,255,255,0.10)" }}
            >
              <div className="flex items-center justify-between gap-2 px-2.5 py-1.5 border-b border-white/[0.08] bg-black/25">
                <div className="flex items-center gap-1.5 min-w-0 flex-wrap">
                  <span className="text-[11px] font-bold tracking-wide text-[#E6ECF8] shrink-0">
                    {acc.name}
                  </span>
                  {acc.activeCount > 0 && (
                    <span className="inline-flex items-center gap-1 text-[9.5px] text-emerald-300 tabular-nums min-w-0 flex-wrap">
                      <span className="w-1.5 h-1.5 rounded-full bg-emerald-400 animate-live-dot shrink-0" />
                      {acc.activeModels && acc.activeModels.length > 0 ? (
                        mergeModelCounts(acc.activeModels, config.modelAliases).map(({ label, count }) => (
                          <span
                            key={label}
                            className="bg-emerald-500/15 border border-emerald-400/25 px-1 py-[1px] rounded-[3px] text-emerald-200"
                          >
                            {label}×{count}
                          </span>
                        ))
                      ) : (
                        <span>
                          {acc.activeCount} 在途
                          {acc.activeModel ? ` · ${acc.activeModel}` : ""}
                        </span>
                      )}
                    </span>
                  )}
                </div>
                <div className="flex items-center gap-2 text-[10px] tabular-nums text-[#9BA6BD] shrink-0">
                  {acc.calls1h > 0 && <span>1h {acc.calls1h}{t.callsUnit}</span>}
                  {acc.credits !== null && acc.credits !== undefined && (
                    <span>{fmtCreditsHero(acc.credits)}</span>
                  )}
                </div>
              </div>

              {acc.pools.map((pool, idx) => (
                <PoolRow key={pool.id} pool={pool} withDivider={idx > 0} t={t} />
              ))}
            </div>
          ))}
        </div>

        {/* Pure Quota Active Threads Footer */}
        <div className="px-3 py-1.5 border-t border-white/[0.10] bg-[#111520] flex items-center justify-between gap-2 text-[10.5px] shrink-0">
          <div className="flex items-center gap-1.5 min-w-0 truncate text-[#AAB4C9]">
            <Activity className="w-3.5 h-3.5 text-emerald-400 shrink-0" />
            {snapshot.activeFlights.length > 0 ? (
              <span className="truncate tabular-nums">
                <strong className="text-white">
                  {snapshot.activeFlights.length} {t.activeThreads}
                </strong>
                {" · "}
                {snapshot.activeFlights
                  .slice(0, 3)
                  .map(
                    (f) =>
                      `${resolveModelAlias(
                        f.model,
                        f.shortName ?? f.model,
                        config.modelAliases,
                        f.model.replace("gemini-4-", "g4-").replace("gpt-", "")
                      )} (${Math.round(f.elapsed_sec)}s)`
                  )
                  .join(" · ")}
              </span>
            ) : (
              <span className="text-[#7E889E]">{t.noActiveThreads}</span>
            )}
          </div>

          <span className="inline-flex items-center gap-1.5 text-[10px] font-medium text-[#7E8AA2] tabular-nums shrink-0">
            {(snapshot.peers ?? []).filter((p) => p.online).length > 0 ? (
              <>
                <span className="w-1.5 h-1.5 rounded-full bg-violet-400" />
                <span className="text-violet-300">
                  {(snapshot.peers ?? []).filter((p) => p.online).length} {t.linkedPeers}
                </span>
              </>
            ) : (
              <span>{snapshot.transport === "HTTP" ? "HTTP" : "IPC"}</span>
            )}
          </span>
        </div>
      </div>
    </div>
  );
};
