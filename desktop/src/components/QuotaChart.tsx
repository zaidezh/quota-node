import React, { useMemo, useState } from "react";
import type { AppLang, HistorySeriesPoint } from "../types";
import { useI18n } from "../i18n";

interface QuotaChartProps {
  series: HistorySeriesPoint[];
  height?: number;
  lang?: AppLang;
}

interface SeriesConfig {
  key: "codex" | "codexStep" | "gemini" | "gemini5h" | "claude";
  labelKey: "seriesCodex" | "seriesCodexStep" | "seriesGemini" | "seriesGemini5h" | "seriesClaude";
  color: string;
  dashed?: boolean;
  defaultOn: boolean;
}

const SERIES_CONFIGS: SeriesConfig[] = [
  { key: "codex", labelKey: "seriesCodex", color: "#4EA8DE", defaultOn: true },
  { key: "codexStep", labelKey: "seriesCodexStep", color: "#7FC3EC", dashed: true, defaultOn: true },
  { key: "gemini", labelKey: "seriesGemini", color: "#3DD598", defaultOn: true },
  { key: "gemini5h", labelKey: "seriesGemini5h", color: "#7CE5BA", dashed: true, defaultOn: false },
  { key: "claude", labelKey: "seriesClaude", color: "#E58E52", defaultOn: true },
];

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

/** Build continuous smooth SVG path segments, breaking cleanly on quota resets, offline gaps (>75m), or unpolled vertical cliffs. */
function buildContinuousPath(
  pts: Array<{ t: number; x: number; y: number; v: number }>
): string {
  if (pts.length < 2) return "";
  const cmds: string[] = [];
  for (let i = 0; i < pts.length; i++) {
    const p = pts[i];
    if (i === 0) {
      cmds.push(`M${p.x.toFixed(1)},${p.y.toFixed(1)}`);
      continue;
    }
    const prev = pts[i - 1];
    const dt = p.t - prev.t;
    const dv = p.v - prev.v;
    // Break cleanly on: (1) upward quota reset, (2) >75 min offline/unpolled gap, (3) synthetic instant cliff drop
    if (dv > 5.0 || dt > 4500 || (dt < 120 && dv < -4.0)) {
      cmds.push(`M${p.x.toFixed(1)},${p.y.toFixed(1)}`);
    } else {
      cmds.push(`L${p.x.toFixed(1)},${p.y.toFixed(1)}`);
    }
  }
  return cmds.join(" ");
}

/** Build merged staircase SVG path (collapsing identical plateau values so stroke-dasharray stays uniform). */
function buildStaircasePath(
  pts: Array<{ t: number; x: number; y: number; v: number }>
): string {
  if (pts.length < 2) return "";
  const merged: Array<{ t0: number; t1: number; x0: number; x1: number; y: number; v: number }> = [];
  for (const p of pts) {
    const last = merged[merged.length - 1];
    if (last && Math.abs(last.v - p.v) < 0.01 && p.t - last.t1 <= 4500) {
      last.x1 = p.x;
      last.t1 = p.t;
    } else {
      merged.push({ t0: p.t, t1: p.t, x0: p.x, x1: p.x, y: p.y, v: p.v });
    }
  }
  const cmds: string[] = [];
  for (let i = 0; i < merged.length; i++) {
    const run = merged[i];
    if (i === 0) {
      cmds.push(`M${run.x0.toFixed(1)},${run.y.toFixed(1)}`);
      if (run.x1 > run.x0 + 0.2) {
        cmds.push(`H${run.x1.toFixed(1)}`);
      }
      continue;
    }
    const prev = merged[i - 1];
    if (run.v - prev.v > 5.0 || run.t0 - prev.t1 > 4500) {
      cmds.push(`M${run.x0.toFixed(1)},${run.y.toFixed(1)}`);
    } else {
      cmds.push(`H${run.x0.toFixed(1)}`);
      cmds.push(`V${run.y.toFixed(1)}`);
    }
    if (run.x1 > run.x0 + 0.2) {
      cmds.push(`H${run.x1.toFixed(1)}`);
    }
  }
  return cmds.join(" ");
}

export const QuotaChart: React.FC<QuotaChartProps> = ({ series, height = 270, lang }) => {
  const { t } = useI18n(lang);
  const [visible, setVisible] = useState<Record<string, boolean>>({
    codex: true,
    codexStep: true,
    gemini: true,
    gemini5h: false,
    claude: true,
  });
  const [autoZoom, setAutoZoom] = useState(false);
  const [hoverIdx, setHoverIdx] = useState<number | null>(null);

  const W = 960;
  const H = height;
  const padL = 44;
  const padR = 16;
  const padT = 14;
  const padB = 26;
  const plotW = W - padL - padR;
  const plotH = H - padT - padB;

  const { minT, maxT, minY, maxY, spanHours } = useMemo(() => {
    if (!series.length) {
      return { minT: 0, maxT: 1, minY: 0, maxY: 100, spanHours: 1 };
    }
    const t0 = series[0].t;
    const t1 = Math.max(t0 + 60, series[series.length - 1].t);
    let lo = 100;
    let hi = 0;
    if (autoZoom) {
      for (const p of series) {
        const vals: Array<number | null | undefined> = [];
        if (visible.codex) vals.push(p.codexSmoothPct);
        if (visible.codexStep) vals.push(p.codexServerPct);
        if (visible.gemini) vals.push(p.geminiWeeklyPct);
        if (visible.gemini5h) vals.push(p.gemini5hPct);
        if (visible.claude) vals.push(p.claudeWeeklyPct);
        for (const v of vals) {
          if (typeof v === "number" && Number.isFinite(v)) {
            if (v < lo) lo = v;
            if (v > hi) hi = v;
          }
        }
      }
      if (lo >= hi) {
        lo = 0;
        hi = 100;
      } else {
        const margin = Math.max(2.5, (hi - lo) * 0.14);
        lo = Math.max(0, Math.floor((lo - margin) / 2) * 2);
        hi = Math.min(100, Math.ceil((hi + margin) / 2) * 2);
      }
    } else {
      lo = 0;
      hi = 100;
    }
    return {
      minT: t0,
      maxT: t1,
      minY: lo,
      maxY: hi,
      spanHours: (t1 - t0) / 3600,
    };
  }, [series, autoZoom, visible]);

  const toX = (t: number) => padL + ((t - minT) / Math.max(1, maxT - minT)) * plotW;
  const toY = (v: number) =>
    padT + (1 - (Math.max(minY, Math.min(maxY, v)) - minY) / Math.max(1, maxY - minY)) * plotH;

  const paths = useMemo(() => {
    const extract = (getter: (p: HistorySeriesPoint) => number | null | undefined) => {
      const arr: Array<{ t: number; x: number; y: number; v: number }> = [];
      for (const p of series) {
        const v = getter(p);
        if (typeof v === "number" && Number.isFinite(v)) {
          arr.push({ t: p.t, x: toX(p.t), y: toY(v), v });
        }
      }
      return arr;
    };

    return {
      codex: visible.codex ? buildContinuousPath(extract((p) => p.codexSmoothPct)) : "",
      codexStep: visible.codexStep ? buildStaircasePath(extract((p) => p.codexServerPct)) : "",
      gemini: visible.gemini ? buildContinuousPath(extract((p) => p.geminiWeeklyPct)) : "",
      gemini5h: visible.gemini5h ? buildContinuousPath(extract((p) => p.gemini5hPct)) : "",
      claude: visible.claude ? buildContinuousPath(extract((p) => p.claudeWeeklyPct)) : "",
    };
  }, [series, visible, minT, maxT, minY, maxY]);

  const yTicks = useMemo(() => {
    const count = 4;
    const arr: number[] = [];
    for (let i = 0; i <= count; i++) {
      arr.push(minY + ((maxY - minY) * i) / count);
    }
    return arr;
  }, [minY, maxY]);

  const xTicks = useMemo(() => {
    const count = 5;
    const arr: number[] = [];
    for (let i = 0; i <= count; i++) {
      arr.push(minT + ((maxT - minT) * i) / count);
    }
    return arr;
  }, [minT, maxT]);

  const handleMouseMove = (e: React.MouseEvent<SVGSVGElement>) => {
    if (!series.length) return;
    const rect = e.currentTarget.getBoundingClientRect();
    const relX = ((e.clientX - rect.left) / Math.max(1, rect.width)) * W;
    if (relX < padL || relX > W - padR) {
      setHoverIdx(null);
      return;
    }
    const targetT = minT + ((relX - padL) / plotW) * (maxT - minT);
    // Binary search nearest point
    let lo = 0;
    let hi = series.length - 1;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (series[mid].t < targetT) lo = mid + 1;
      else hi = mid;
    }
    if (lo > 0 && Math.abs(series[lo - 1].t - targetT) < Math.abs(series[lo].t - targetT)) {
      lo -= 1;
    }
    setHoverIdx(lo);
  };

  const hoverPt = hoverIdx !== null ? series[hoverIdx] : null;
  const hoverX = hoverPt ? toX(hoverPt.t) : null;

  return (
    <div className="flex flex-col h-full">
      {/* Legend & Zoom Controls */}
      <div className="flex items-center justify-between gap-2 mb-2 flex-wrap">
        <div className="flex items-center gap-1.5 flex-wrap">
          {SERIES_CONFIGS.map((sc) => {
            const on = visible[sc.key];
            return (
              <button
                key={sc.key}
                type="button"
                onClick={() => setVisible((prev) => ({ ...prev, [sc.key]: !prev[sc.key] }))}
                className={`inline-flex items-center gap-1.5 px-2.5 py-1 text-[11px] font-medium rounded-[4px] border transition-colors cursor-pointer ${
                  on
                    ? "bg-[#1D2129] text-[#EDF0F5] border-white/[0.12]"
                    : "bg-[#12151A] text-[#687182] border-white/[0.05] hover:text-[#9AA3B2]"
                }`}
              >
                <span
                  className="inline-block w-3 h-[2px]"
                  style={{
                    backgroundColor: sc.dashed ? "transparent" : sc.color,
                    borderTop: sc.dashed ? `2px dashed ${sc.color}` : "none",
                    opacity: on ? 1 : 0.35,
                  }}
                />
                {t[sc.labelKey]}
              </button>
            );
          })}
        </div>

        <button
          type="button"
          onClick={() => setAutoZoom((z) => !z)}
          className={`px-2.5 py-1 text-[11px] font-medium rounded-[4px] border transition-colors cursor-pointer ${
            autoZoom
              ? "bg-[#E6B84C]/15 text-[#E6B84C] border-[#E6B84C]/40"
              : "bg-[#15181E] text-[#9AA3B2] border-white/[0.08] hover:text-[#EDF0F5]"
          }`}
        >
          {autoZoom ? t.yAxisAuto : t.yAxisFull}
        </button>
      </div>

      {/* SVG Plot Area */}
      <div className="relative flex-1 min-h-0">
        {series.length < 2 ? (
          <div className="w-full h-full flex items-center justify-center text-[12px] text-[#7E889E]">
            {t.noChartData}
          </div>
        ) : (
          <svg
            viewBox={`0 0 ${W} ${H}`}
            className="w-full h-full block"
            preserveAspectRatio="none"
            onMouseMove={handleMouseMove}
            onMouseLeave={() => setHoverIdx(null)}
          >
            {/* Horizontal gridlines & Y labels */}
            {yTicks.map((val, idx) => {
              const y = toY(val);
              return (
                <g key={idx}>
                  <line
                    x1={padL}
                    x2={W - padR}
                    y1={y}
                    y2={y}
                    stroke="rgba(255,255,255,0.055)"
                    strokeWidth="1"
                  />
                  <text
                    x={padL - 8}
                    y={y + 3.5}
                    textAnchor="end"
                    fill="#788296"
                    fontSize="11"
                    className="tabular-nums"
                  >
                    {val.toFixed(0)}%
                  </text>
                </g>
              );
            })}

            {/* Vertical gridlines & X time labels */}
            {xTicks.map((tVal, idx) => {
              const x = toX(tVal);
              return (
                <g key={idx}>
                  <line
                    x1={x}
                    x2={x}
                    y1={padT}
                    y2={H - padB}
                    stroke="rgba(255,255,255,0.035)"
                    strokeWidth="1"
                  />
                  <text
                    x={x}
                    y={H - 7}
                    textAnchor={idx === 0 ? "start" : idx === xTicks.length - 1 ? "end" : "middle"}
                    fill="#788296"
                    fontSize="11"
                    className="tabular-nums"
                  >
                    {fmtTimeShort(tVal, spanHours)}
                  </text>
                </g>
              );
            })}

            {/* Curves: dashed reference lines underneath, solid curves crisp on top */}
            {paths.codexStep && (
              <path
                d={paths.codexStep}
                fill="none"
                stroke="#7FC3EC"
                strokeOpacity="0.45"
                strokeWidth="1.25"
                strokeDasharray="4 3"
                vectorEffect="non-scaling-stroke"
              />
            )}
            {paths.gemini5h && (
              <path
                d={paths.gemini5h}
                fill="none"
                stroke="#7CE5BA"
                strokeOpacity="0.55"
                strokeWidth="1.35"
                strokeDasharray="4 3"
                vectorEffect="non-scaling-stroke"
              />
            )}
            {paths.claude && (
              <path
                d={paths.claude}
                fill="none"
                stroke="#E58E52"
                strokeWidth="2.1"
                strokeLinejoin="round"
                strokeLinecap="round"
                vectorEffect="non-scaling-stroke"
              />
            )}
            {paths.gemini && (
              <path
                d={paths.gemini}
                fill="none"
                stroke="#3DD598"
                strokeWidth="2.1"
                strokeLinejoin="round"
                strokeLinecap="round"
                vectorEffect="non-scaling-stroke"
              />
            )}
            {paths.codex && (
              <path
                d={paths.codex}
                fill="none"
                stroke="#4EA8DE"
                strokeWidth="2.2"
                strokeLinejoin="round"
                strokeLinecap="round"
                vectorEffect="non-scaling-stroke"
              />
            )}

            {/* Hover crosshair & active dots */}
            {hoverPt && hoverX !== null && (
              <g>
                <line
                  x1={hoverX}
                  x2={hoverX}
                  y1={padT}
                  y2={H - padB}
                  stroke="rgba(230,184,76,0.38)"
                  strokeWidth="1"
                  strokeDasharray="3 3"
                />
                {visible.codex && typeof hoverPt.codexSmoothPct === "number" && (
                  <circle
                    cx={hoverX}
                    cy={toY(hoverPt.codexSmoothPct)}
                    r="3.8"
                    fill="#4EA8DE"
                    stroke="#0E1014"
                    strokeWidth="1.5"
                  />
                )}
                {visible.gemini && typeof hoverPt.geminiWeeklyPct === "number" && (
                  <circle
                    cx={hoverX}
                    cy={toY(hoverPt.geminiWeeklyPct)}
                    r="3.8"
                    fill="#3DD598"
                    stroke="#0E1014"
                    strokeWidth="1.5"
                  />
                )}
                {visible.claude && typeof hoverPt.claudeWeeklyPct === "number" && (
                  <circle
                    cx={hoverX}
                    cy={toY(hoverPt.claudeWeeklyPct)}
                    r="3.8"
                    fill="#E58E52"
                    stroke="#0E1014"
                    strokeWidth="1.5"
                  />
                )}
              </g>
            )}
          </svg>
        )}

        {/* Hover Tooltip Card */}
        {hoverPt && hoverX !== null && (
          <div
            className="pointer-events-none absolute top-2 z-20 rounded-[6px] bg-[#121723]/95 border border-white/[0.15] px-2.5 py-2 text-[11px] tabular-nums shadow-lg space-y-1 min-w-[168px]"
            style={{
              left: hoverX > W * 0.65 ? undefined : `calc(${(hoverX / W) * 100}% + 12px)`,
              right: hoverX > W * 0.65 ? `calc(${((W - hoverX) / W) * 100}% + 12px)` : undefined,
            }}
          >
            <div className="text-[10.5px] font-semibold text-[#9BA6BD] border-b border-white/[0.08] pb-1">
              {fmtTimeFull(hoverPt.t)}
            </div>
            {typeof hoverPt.codexSmoothPct === "number" && (
              <div className="flex items-center justify-between gap-3">
                <span className="text-[#93C5FD]">GPT 平滑</span>
                <span className="font-bold text-white">
                  {hoverPt.codexSmoothPct.toFixed(2)}%
                  {typeof hoverPt.codexServerPct === "number"
                    ? ` (表${hoverPt.codexServerPct.toFixed(0)}%)`
                    : ""}
                </span>
              </div>
            )}
            {typeof hoverPt.geminiWeeklyPct === "number" && (
              <div className="flex items-center justify-between gap-3">
                <span className="text-emerald-300">Gemini 周池</span>
                <span className="font-bold text-white">
                  {hoverPt.geminiWeeklyPct.toFixed(2)}%
                </span>
              </div>
            )}
            {typeof hoverPt.gemini5hPct === "number" && (
              <div className="flex items-center justify-between gap-3">
                <span className="text-emerald-200/80">Gemini 5h</span>
                <span className="text-[#D8E2F2]">{hoverPt.gemini5hPct.toFixed(1)}%</span>
              </div>
            )}
            {typeof hoverPt.claudeWeeklyPct === "number" && (
              <div className="flex items-center justify-between gap-3">
                <span className="text-amber-300">Claude 周池</span>
                <span className="font-bold text-white">
                  {hoverPt.claudeWeeklyPct.toFixed(2)}%
                </span>
              </div>
            )}
          </div>
        )}
      </div>
    </div>
  );
};
