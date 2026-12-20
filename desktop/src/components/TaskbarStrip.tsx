import React from "react";
import { ChevronUp } from "lucide-react";
import type { AccountCardData, QuotaPoolData, TelemetrySnapshot, UserConfig } from "../types";
import { useI18n, type I18nDict } from "../i18n";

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
  return `-${v.toFixed(2)}/h`;
}

function fmtRemoteRate(v: number | null | undefined): string {
  if (v === null || v === undefined || !Number.isFinite(v) || v < 0.005) return "";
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
  const pct =
    pool.remPct !== null && pool.remPct !== undefined
      ? Math.max(0, Math.min(100, pool.remPct))
      : 0;

  return (
    <div
      className="relative w-full h-full rounded-[4px] overflow-hidden"
      style={{
        backgroundColor: `${pool.bgBase}CC`,
        boxShadow: "inset 0 1px 2px rgba(0,0,0,0.22)",
      }}
    >
      <div
        className="absolute inset-y-0 left-0 transition-[width] duration-150 ease-out"
        style={{
          width: `${Math.min(100, pct + 4)}%`,
          background:
            pct >= 98
              ? `linear-gradient(90deg, ${pool.bgFill} 0%, ${pool.bgFill} 100%)`
              : `linear-gradient(90deg, ${pool.bgFill} 0%, ${pool.bgFill} calc(100% - 22px), ${pool.edgeColor}44 calc(100% - 8px), transparent 100%)`,
        }}
      />
      {pct > 2 && pct < 98 && (
        <div
          className="absolute inset-y-0 w-[26px] pointer-events-none transition-[left] duration-150 ease-out"
          style={{
            left: `calc(${pct}% - 13px)`,
            background: `radial-gradient(ellipse at center, ${pool.edgeColor}4A 0%, transparent 72%)`,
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

/**
 * 3-Row Precision Pool Cell (fills full 48px taskbar height comfortably!):
 * - Row 1: Name (Google's Claude explicitly named "Claude") + calls/hint + independent reset time
 * - Row 2: Quota % (2 decimals) + local 1s rate + cloud/peer rate (☁)
 * - Row 3: Active model(s) & thread count (or compact standby info)
 */
const PoolThreeRowCell: React.FC<{
  displayTitle: string;
  pool: QuotaPoolData;
  detailed: boolean;
  t: I18nDict;
}> = ({ displayTitle, pool, detailed, t }) => {
  const rateVal = pool.rateLive ?? 0;
  const remoteVal = pool.rateRemote ?? 0;
  const isPendingCheckout = rateVal < 0.005 && Boolean(pool.inFlight);
  const remoteStr = fmtRemoteRate(remoteVal);
  const localCnt = pool.activeCount ?? 0;
  const peerCnt = pool.peerActiveCount ?? 0;
  const totalCnt = localCnt + peerCnt;

  // Row 1 middle hint: alert takes priority, else 1h calls in detailed mode
  const row1Mid = pool.alertTag ? (
    <span className="text-[10px] leading-[1.15] font-semibold text-amber-300 tabular-nums truncate text-crisp">
      {pool.alertTag}
    </span>
  ) : detailed && (pool.calls1h ?? 0) > 0 ? (
    <span className="text-[10px] leading-[1.15] font-medium text-[#A9B7CF] tabular-nums shrink-0 text-crisp">
      {pool.calls1h}
      {t.callsUnit}
    </span>
  ) : null;

  // Row 3: Model(s) & count (supports multi-model concurrency & remote peer indicator)
  let row3Content: React.ReactNode;
  if (totalCnt > 0) {
    const models = pool.activeModels ?? [];
    const modelLabel =
      models.length === 0
        ? pool.activeModel ?? ""
        : models.length === 1
          ? `${models[0].shortName}`
          : `${models[0].shortName}×${models[0].count} ${models[1].shortName}×${models[1].count}${
              models.length > 2 ? `+${models.length - 2}` : ""
            }`;

    row3Content = (
      <div className="flex items-center justify-between gap-1 w-full min-w-0">
        <span className="inline-flex items-center gap-[3.5px] text-[10.5px] leading-[1.15] font-medium text-[#E5EEFC] tabular-nums truncate text-crisp">
          <span className="w-[5px] h-[5px] rounded-full bg-emerald-400 animate-live-dot shrink-0" />
          <span className="font-semibold text-emerald-300">{totalCnt}</span>
          <span className="truncate text-[#C9D6EB]">{modelLabel}</span>
        </span>
        {peerCnt > 0 && (
          <span className="text-[10px] leading-[1.15] font-semibold text-violet-300 tabular-nums shrink-0 text-crisp">
            ☁{peerCnt}
          </span>
        )}
      </div>
    );
  } else if (pool.window5hPct !== null && pool.window5hPct !== undefined && pool.window5hPct < 99.9) {
    row3Content = (
      <span className="text-[10px] leading-[1.15] font-medium text-[#98A8C2] tabular-nums truncate text-crisp">
        {t.shortWindow5h} {pool.window5hPct.toFixed(1)}%
      </span>
    );
  } else if (pool.credits !== null && pool.credits !== undefined) {
    row3Content = (
      <span className="text-[10px] leading-[1.15] font-medium text-[#98A8C2] tabular-nums truncate text-crisp">
        {t.idle} · {Math.round(pool.credits)}cr
      </span>
    );
  } else {
    row3Content = (
      <span className="text-[10px] leading-[1.15] font-medium text-[#8694AC] truncate text-crisp">
        {t.idle}
      </span>
    );
  }

  return (
    <div className="flex-1 min-w-0 h-full flex flex-col justify-between px-2 py-[2px] leading-none">
      {/* Row 1: Name + Calls/Hint + Reset Countdown (enlarged for crisp readability, no descender clip) */}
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

      {/* Row 2 (Hero Row — kept unchanged): Large 2-Decimal Quota % + Full-Size Local Rate + Cloud/Peer Rate */}
      <div className="flex items-baseline justify-between gap-1.5 min-w-0 overflow-hidden">
        <div className="flex items-baseline gap-[4px] min-w-0 shrink-0">
          <span className="text-[13.5px] font-bold tabular-nums text-white tracking-tight leading-none text-crisp">
            {fmtPct2(pool.remPct)}
          </span>
          {isPendingCheckout ? (
            <span className="text-[12px] font-bold tracking-widest leading-none text-cyan-300 animate-live-dot text-crisp">
              ···
            </span>
          ) : (
            <span
              className={`text-[12px] font-semibold tabular-nums tracking-tight leading-none text-crisp ${rateColorClass(
                rateVal,
                pool.paceRatio
              )}`}
            >
              {remoteStr || pool.peerInFlight
                ? rateVal >= 0.005
                  ? `-${rateVal.toFixed(2)}`
                  : "0.00"
                : fmtRate(rateVal)}
            </span>
          )}
        </div>

        {(remoteStr || pool.peerInFlight) && (
          <span className="text-[11px] font-semibold tabular-nums leading-none text-violet-300 shrink-0 truncate text-crisp">
            {remoteStr || "☁···"}
          </span>
        )}
      </div>

      {/* Row 3: Active Model(s) & Count */}
      <div className="flex items-center min-w-0">{row3Content}</div>
    </div>
  );
};

/**
 * Full-height rounded big card inside transparent master card:
 * - Zero outer padding between big card and taskbar top/bottom edge (maximizes 3-row height!)
 * - Dual-pool Google Ultra card has NO center divider line, symmetric 2px margins,
 *   left sub-card named after Google account ("Google Ultra") and right sub-card explicitly named "Claude".
 */
const AccountBigCard: React.FC<{
  account: AccountCardData;
  detailed: boolean;
  t: I18nDict;
}> = ({ account, detailed, t }) => {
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

      {/* Foreground 3-Row Content (aligned with uniform 4px center gap) */}
      <div className="relative z-10 w-full h-full flex items-stretch gap-[4px]">
        {p0 && (
          <PoolThreeRowCell
            displayTitle={account.name}
            pool={p0}
            detailed={detailed}
            t={t}
          />
        )}
        {isDual && p1 && (
          <PoolThreeRowCell
            displayTitle={p1.label || "Claude"}
            pool={p1}
            detailed={detailed}
            t={t}
          />
        )}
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
  const detailed = config.mode !== "compact";
  const totalFlights = snapshot.activeFlights.length;
  const onlinePeers = (snapshot.peers ?? []).filter((p) => p.online).length;
  const hasData = snapshot.accounts.length > 0;

  // Transparent master wrapper when collapsed; zero-border-shift overlay when expanded (0px squeeze!)
  return (
    <div
      role="button"
      tabIndex={0}
      onKeyDown={(e) => {
        if (e.key === "Enter" || e.key === " ") onToggleFlyout();
      }}
      title={t.clickToExpand}
      className={`relative w-full h-full flex items-stretch gap-[4px] p-0 border-0 cursor-pointer select-none transition-colors duration-100 ${
        flyoutOpen ? "bg-[#121826]/92" : "bg-transparent"
      }`}
    >
      {flyoutOpen && (
        <div
          className="absolute inset-0 pointer-events-none z-20"
          style={{
            boxShadow:
              "inset 1px 0 0 rgba(59,130,246,0.70), inset -1px 0 0 rgba(59,130,246,0.70), inset 0 -1px 0 rgba(59,130,246,0.70)",
          }}
        />
      )}
      {!hasData ? (
        <div
          className="flex-1 h-full rounded-[7px] flex items-center justify-center gap-2 text-[11px] text-[#C6D3EA] border border-[#BFD4FA]/[0.20]"
          style={{
            background:
              "linear-gradient(180deg, rgba(48, 62, 88, 0.90) 0%, rgba(30, 40, 60, 0.92) 100%)",
          }}
        >
          <span className="w-1.5 h-1.5 rounded-full bg-amber-400 animate-live-dot" />
          <span>{t.connectingBus}</span>
        </div>
      ) : (
        snapshot.accounts.map((acc) => (
          <AccountBigCard key={acc.id} account={acc} detailed={detailed} t={t} />
        ))
      )}

      {/* Rightmost Independent Narrow Rounded Big Card (full height, matching frosted slate-glass shell) */}
      <div
        className={`w-[26px] shrink-0 h-full rounded-[7px] flex flex-col items-center justify-between py-[4px] border transition-colors ${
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
            className={`text-[11px] font-bold tabular-nums leading-none text-crisp ${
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
          className={`w-3.5 h-3.5 leading-none transition-transform duration-150 ${
            flyoutOpen ? "rotate-180 text-[#60A5FA]" : "text-[#9CA6BC]"
          }`}
        />
      </div>
    </div>
  );
};
