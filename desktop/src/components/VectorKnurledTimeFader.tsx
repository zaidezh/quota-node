import React, { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { AppLang } from "../types";

export interface VectorKnurledTimeFaderProps {
  roleLabel: "起" | "止";
  valueUnix: number;
  otherUnix: number;
  onChangeUnix: (nextUnix: number) => void;
  onPreviewUnix?: (previewUnix: number | null) => void;
  anchorBadge?: string;
  minuteStep?: number;
  lang?: AppLang;
}

const WEEKDAYS_ZH = ["周日", "周一", "周二", "周三", "周四", "周五", "周六"];
const WEEKDAYS_EN = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

// Dark Cockpit palette matching quota-node v0.6.1
const COCKPIT = {
  panelBg: "#12151B",
  canvasBg: "#0E1014",
  calloutBg: "#171B23",
  fg: "#EDF0F5",
  muted: "#7D8799",
  axisLine: "#384152",
  gridMajor: "#252B37",
  frontier: "#E6B84C",
  frontierFill: "rgba(230, 184, 76, 0.14)",
};

function toLocalParts(unixSec: number) {
  const d = new Date(unixSec * 1000);
  return {
    y: d.getFullYear(),
    mo: d.getMonth(),
    d: d.getDate(),
    w: d.getDay(),
    h: d.getHours(),
    mi: d.getMinutes(),
    sec: d.getSeconds() + d.getMilliseconds() / 1000,
  };
}

function fromLocalParts(p: {
  y: number;
  mo: number;
  d: number;
  h: number;
  mi: number;
  sec?: number;
}): number {
  return new Date(p.y, p.mo, p.d, p.h, p.mi, Math.floor(p.sec || 0)).getTime() / 1000;
}

function daysInMonth(y: number, mo: number): number {
  return new Date(y, mo + 1, 0).getDate();
}

/**
 * Pure-SVG Parallel Dual-Layer Diamond-Knurled Linear Time Fader:
 * - C^0 continuous month (top) and hour/day (bottom) non-linear rulers: zero jump across midnight or 1st of month.
 * - Sub-step continuous analog glide (`onPreviewUnix`) drives the chart live at 60/120fps while dragging.
 * - Proportional grid-aware first-step alignment + midnight/month boundary tactile detents.
 * - Shift-drag for 1-minute fine scrub; wheel scrub; zero-height-shift inline `-10 -5 -1 [val] +1 +5 +10` adjuster.
 */
export const VectorKnurledTimeFader: React.FC<VectorKnurledTimeFaderProps> = ({
  roleLabel,
  valueUnix,
  otherUnix,
  onChangeUnix,
  onPreviewUnix,
  anchorBadge,
  minuteStep = 10,
  lang = "zh",
}) => {
  const isEn = lang === "en";
  const hostRef = useRef<HTMLDivElement | null>(null);
  const [width, setWidth] = useState<number>(360);
  const [activeTrack, setActiveTrack] = useState<"date" | "time" | null>(null);
  const [datePhasePx, setDatePhasePx] = useState<number>(0);
  const [timePhasePx, setTimePhasePx] = useState<number>(0);

  const [visualUnix, setVisualUnix] = useState<number>(valueUnix);
  const visualUnixRef = useRef<number>(valueUnix);
  const targetUnixRef = useRef<number>(valueUnix);
  const rafRef = useRef<number | null>(null);

  const [editMode, setEditMode] = useState<"year" | "minute" | null>(null);
  const [draftNumber, setDraftNumber] = useState<string>("");

  const dragRef = useRef<{
    track: "date" | "time";
    lastX: number;
    accumPx: number;
    snappedUnix: number;
  } | null>(null);

  useEffect(() => {
    const el = hostRef.current;
    if (!el) return;
    const sync = () => {
      const w = Math.floor(el.getBoundingClientRect().width);
      if (w > 120) setWidth(w);
    };
    sync();
    const ro = new ResizeObserver(sync);
    ro.observe(el);
    return () => ro.disconnect();
  }, []);

  const startSmoothGlide = useCallback((nextTarget: number) => {
    targetUnixRef.current = nextTarget;
    if (rafRef.current !== null) return;

    const tick = () => {
      const cur = visualUnixRef.current;
      const tgt = targetUnixRef.current;
      const diff = tgt - cur;
      if (Math.abs(diff) < 1.5 || Math.abs(diff) > 45 * 86400) {
        visualUnixRef.current = tgt;
        setVisualUnix(tgt);
        rafRef.current = null;
        return;
      }
      const next = cur + diff * 0.28;
      visualUnixRef.current = next;
      setVisualUnix(next);
      rafRef.current = requestAnimationFrame(tick);
    };
    rafRef.current = requestAnimationFrame(tick);
  }, []);

  useEffect(() => {
    if (!dragRef.current) {
      startSmoothGlide(valueUnix);
    }
  }, [valueUnix, startSmoothGlide]);

  useEffect(() => {
    return () => {
      if (rafRef.current !== null) cancelAnimationFrame(rafRef.current);
    };
  }, []);

  const shiftDaysExact = useCallback((baseUnix: number, deltaDays: number) => {
    const p = toLocalParts(baseUnix);
    return fromLocalParts({ ...p, d: p.d + deltaDays, sec: 0 });
  }, []);

  const computeNextTimeStep = useCallback(
    (baseUnix: number, dir: 1 | -1, stepMin: number, basePx: number) => {
      const stepSec = stepMin * 60;
      const tzOffsetSec = -new Date(baseUnix * 1000).getTimezoneOffset() * 60;
      const localSec = Math.round(baseUnix + tzOffsetSec);
      const rem = ((localSec % stepSec) + stepSec) % stepSec;

      let deltaSec: number;
      if (rem === 0) {
        deltaSec = dir * stepSec;
      } else if (dir > 0) {
        deltaSec = stepSec - rem;
      } else {
        deltaSec = -rem;
      }

      const frac = Math.max(0.25, Math.abs(deltaSec) / stepSec);
      const curP = toLocalParts(baseUnix);
      const minOfDay = curP.h * 60 + curP.mi + curP.sec / 60;
      const crossesMidnight =
        dir > 0
          ? minOfDay + Math.abs(deltaSec) / 60 >= 1440
          : minOfDay - Math.abs(deltaSec) / 60 < 0;
      const detent = crossesMidnight ? 1.85 : 1.0;

      return {
        nextUnix: baseUnix + deltaSec,
        deltaSec,
        requiredPx: Math.max(3.5, basePx * frac * detent),
      };
    },
    []
  );

  const computeNextDateStep = useCallback(
    (baseUnix: number, dir: 1 | -1, basePx: number) => {
      const curP = toLocalParts(baseUnix);
      const crossesMonth =
        dir > 0 ? curP.d === daysInMonth(curP.y, curP.mo) : curP.d === 1;
      const detent = crossesMonth ? 1.9 : 1.0;
      const nextUnix = shiftDaysExact(baseUnix, dir);
      return {
        nextUnix,
        deltaSec: nextUnix - baseUnix,
        requiredPx: basePx * detent,
      };
    },
    [shiftDaysExact]
  );

  const handleTrackPointerDown = (
    track: "date" | "time",
    e: React.PointerEvent<SVGRectElement>
  ) => {
    e.preventDefault();
    e.currentTarget.setPointerCapture(e.pointerId);
    if (rafRef.current !== null) {
      cancelAnimationFrame(rafRef.current);
      rafRef.current = null;
    }
    setActiveTrack(track);
    visualUnixRef.current = valueUnix;
    targetUnixRef.current = valueUnix;
    setVisualUnix(valueUnix);
    dragRef.current = {
      track,
      lastX: e.clientX,
      accumPx: 0,
      snappedUnix: valueUnix,
    };
  };

  const handleTrackPointerMove = (e: React.PointerEvent<SVGRectElement>) => {
    const st = dragRef.current;
    if (!st) return;
    const dx = e.clientX - st.lastX;
    if (dx === 0) return;
    st.lastX = e.clientX;

    if (st.track === "date") {
      setDatePhasePx((p) => (p + dx) % 6);
    } else {
      setTimePhasePx((p) => (p + dx) % 6);
    }

    st.accumPx += dx;
    const fineMode = e.shiftKey || minuteStep <= 1;
    const effStepMin = fineMode ? 1 : minuteStep;
    const basePx = st.track === "date" ? 15 : fineMode ? 4.5 : 11;

    let nextSnapped = st.snappedUnix;
    let guard = 0;
    while (Math.abs(st.accumPx) > 0.5 && guard < 64) {
      guard += 1;
      const dir = (st.accumPx >= 0 ? 1 : -1) as 1 | -1;
      const info =
        st.track === "date"
          ? computeNextDateStep(nextSnapped, dir, basePx)
          : computeNextTimeStep(nextSnapped, dir, effStepMin, basePx);

      if (Math.abs(st.accumPx) < info.requiredPx) break;
      st.accumPx -= dir * info.requiredPx;
      nextSnapped = info.nextUnix;
      if (
        st.track === "time" &&
        toLocalParts(nextSnapped).d !== toLocalParts(st.snappedUnix).d
      ) {
        setDatePhasePx((p) => (p + dir * 3) % 6);
      }
    }

    if (nextSnapped !== st.snappedUnix) {
      st.snappedUnix = nextSnapped;
      onChangeUnix(nextSnapped);
    }

    let subOffsetSec = 0;
    if (Math.abs(st.accumPx) > 0.05) {
      const dir = (st.accumPx >= 0 ? 1 : -1) as 1 | -1;
      const pending =
        st.track === "date"
          ? computeNextDateStep(st.snappedUnix, dir, basePx)
          : computeNextTimeStep(st.snappedUnix, dir, effStepMin, basePx);
      const frac = Math.min(0.96, Math.abs(st.accumPx) / pending.requiredPx);
      subOffsetSec = frac * pending.deltaSec;
    }

    const continuousUnix = st.snappedUnix + subOffsetSec;
    visualUnixRef.current = continuousUnix;
    targetUnixRef.current = continuousUnix;
    setVisualUnix(continuousUnix);
    onPreviewUnix?.(Math.round(continuousUnix));
  };

  const handleTrackPointerUp = () => {
    const st = dragRef.current;
    if (!st) return;
    const effStepMin = minuteStep <= 1 ? 1 : minuteStep;
    const basePx = st.track === "date" ? 15 : minuteStep <= 1 ? 4.5 : 11;

    let finalUnix = st.snappedUnix;
    if (Math.abs(st.accumPx) > 0.5) {
      const dir = (st.accumPx >= 0 ? 1 : -1) as 1 | -1;
      const pending =
        st.track === "date"
          ? computeNextDateStep(st.snappedUnix, dir, basePx)
          : computeNextTimeStep(st.snappedUnix, dir, effStepMin, basePx);
      if (Math.abs(st.accumPx) >= pending.requiredPx * 0.55) {
        finalUnix = pending.nextUnix;
        onChangeUnix(finalUnix);
      }
    }

    dragRef.current = null;
    setActiveTrack(null);
    onPreviewUnix?.(null);
    startSmoothGlide(finalUnix);
  };

  const handleTrackWheel = (
    track: "date" | "time",
    e: React.WheelEvent<SVGRectElement>
  ) => {
    e.preventDefault();
    const dir = (e.deltaY < 0 ? 1 : -1) as 1 | -1;
    if (track === "date") {
      setDatePhasePx((p) => (p + dir * 4) % 6);
      onChangeUnix(shiftDaysExact(valueUnix, dir));
    } else {
      setTimePhasePx((p) => (p + dir * 4) % 6);
      const effStep = e.shiftKey ? 1 : minuteStep;
      const info = computeNextTimeStep(valueUnix, dir, effStep, 11);
      onChangeUnix(info.nextUnix);
    }
  };

  const readoutParts = useMemo(() => toLocalParts(valueUnix), [valueUnix]);
  const visualParts = useMemo(() => toLocalParts(visualUnix), [visualUnix]);

  const bezelX = 32;
  const bezelW = Math.max(120, width - bezelX - 4);
  const midX = bezelX + bezelW / 2;
  const halfSpanPx = Math.max(54, bezelW / 2 - 10);

  const { dateMarks, timeMarks, otherShadowX } = useMemo(() => {
    const vp = visualParts;
    const dimCur = daysInMonth(vp.y, vp.mo);
    const monthProgress =
      (vp.d - 1 + (vp.h + vp.mi / 60 + vp.sec / 3600) / 24) / Math.max(1, dimCur);

    const centerDateReserve = 78;
    const centerTimeReserve = anchorBadge ? 64 : 50;

    const mCandidates: Array<{
      key: string;
      x: number;
      text: string;
      major: boolean;
      targetUnix: number;
    }> = [];

    for (let k = -6; k <= 6; k++) {
      const o = k - monthProgress;
      if (Math.abs(o) < 0.08) continue;
      const pos = (Math.sign(o) * Math.abs(o)) / (Math.abs(o) + 1.35);
      const dObj = new Date(vp.y, vp.mo + k, 1);
      const ny = dObj.getFullYear();
      const nmo = dObj.getMonth();
      const nd = Math.min(readoutParts.d, daysInMonth(ny, nmo));
      mCandidates.push({
        key: `m-${ny}-${nmo}`,
        x: midX + pos * halfSpanPx,
        text: isEn
          ? nmo === 0
            ? `${String(ny).slice(2)}/1`
            : `M${nmo + 1}`
          : nmo === 0
            ? `${String(ny).slice(2)}年1月`
            : `${nmo + 1}月`,
        major: nmo === 0 || Math.abs(k) === 1,
        targetUnix: fromLocalParts({
          ...readoutParts,
          y: ny,
          mo: nmo,
          d: nd,
          sec: 0,
        }),
      });
    }

    const keptDate: typeof mCandidates = [];
    for (const side of [-1, 1]) {
      const sideList = mCandidates
        .filter((c) => Math.sign(c.x - midX) === side)
        .sort(
          (a, b) =>
            (b.major ? 1 : 0) - (a.major ? 1 : 0) ||
            Math.abs(a.x - midX) - Math.abs(b.x - midX)
        );
      for (const c of sideList) {
        const estW = c.text.length * 6.8 + 6;
        if (
          Math.abs(c.x - midX) < centerDateReserve + estW / 2 ||
          c.x - estW / 2 < bezelX + 2 ||
          c.x + estW / 2 > bezelX + bezelW - 2
        ) {
          continue;
        }
        if (
          keptDate.some(
            (k) => Math.abs(k.x - c.x) < (k.text.length * 6.8 + estW) / 2 + 7
          )
        ) {
          continue;
        }
        keptDate.push(c);
      }
    }

    const tCandidates: Array<{
      key: string;
      x: number;
      text: string;
      major: boolean;
      targetUnix: number;
    }> = [];

    const tzOffsetSec = -new Date(visualUnix * 1000).getTimezoneOffset() * 60;
    const absLocalHourBase = Math.floor((visualUnix + tzOffsetSec) / 3600);
    for (let k = -8; k <= 8; k++) {
      const absH = absLocalHourBase + k;
      const hOfDay = ((absH % 24) + 24) % 24;
      if (hOfDay === 0) continue;
      const tMarkUnix = absH * 3600 - tzOffsetSec;
      const oHours = (tMarkUnix - visualUnix) / 3600;
      if (Math.abs(oHours) < 0.15) continue;
      const pos = (Math.sign(oHours) * Math.abs(oHours)) / (Math.abs(oHours) + 4.5);
      tCandidates.push({
        key: `ah-${absH}`,
        x: midX + pos * halfSpanPx,
        text: isEn ? `${hOfDay}h` : `${hOfDay}时`,
        major: hOfDay % 6 === 0,
        targetUnix: tMarkUnix,
      });
    }

    const absLocalDayBase = Math.floor((visualUnix + tzOffsetSec) / 86400);
    for (let j = -3; j <= 4; j++) {
      const absD = absLocalDayBase + j;
      const tMidUnix = absD * 86400 - tzOffsetSec;
      const oHours = (tMidUnix - visualUnix) / 3600;
      if (Math.abs(oHours) < 0.15) continue;
      const pos = (Math.sign(oHours) * Math.abs(oHours)) / (Math.abs(oHours) + 4.5);
      const dp = toLocalParts(tMidUnix);
      tCandidates.push({
        key: `ad-${dp.y}-${dp.mo}-${dp.d}`,
        x: midX + pos * halfSpanPx,
        text: isEn
          ? `${dp.mo + 1}/${dp.d}`
          : dp.d === 1
            ? `${dp.mo + 1}月1日`
            : `${dp.d}日`,
        major: true,
        targetUnix: tMidUnix,
      });
    }

    const keptTime: typeof tCandidates = [];
    for (const side of [-1, 1]) {
      const sideList = tCandidates
        .filter((c) => Math.sign(c.x - midX) === side)
        .sort(
          (a, b) =>
            (b.major ? 1 : 0) - (a.major ? 1 : 0) ||
            Math.abs(a.x - midX) - Math.abs(b.x - midX)
        );
      for (const c of sideList) {
        const estW = c.text.length * 6.8 + 6;
        if (
          Math.abs(c.x - midX) < centerTimeReserve + estW / 2 ||
          c.x - estW / 2 < bezelX + 2 ||
          c.x + estW / 2 > bezelX + bezelW - 2
        ) {
          continue;
        }
        if (
          keptTime.some(
            (k) => Math.abs(k.x - c.x) < (k.text.length * 6.8 + estW) / 2 + 7
          )
        ) {
          continue;
        }
        keptTime.push(c);
      }
    }

    const diffHours = (otherUnix - visualUnix) / 3600;
    const shadowX =
      Math.abs(diffHours) > 0.08
        ? midX +
          ((Math.sign(diffHours) * Math.abs(diffHours)) /
            (Math.abs(diffHours) + 4.5)) *
            halfSpanPx
        : null;

    return {
      dateMarks: keptDate,
      timeMarks: keptTime,
      otherShadowX: shadowX,
    };
  }, [
    visualParts,
    visualUnix,
    otherUnix,
    readoutParts,
    midX,
    halfSpanPx,
    bezelX,
    bezelW,
    anchorBadge,
    isEn,
  ]);

  const uid = roleLabel === "起" ? "start" : "end";
  const badgeText = isEn ? (roleLabel === "起" ? "FROM" : "TO") : roleLabel;

  const openYearAdjuster = () => {
    setDraftNumber(String(readoutParts.y));
    setEditMode((m) => (m === "year" ? null : "year"));
  };

  const openMinuteAdjuster = () => {
    setDraftNumber(String(readoutParts.mi).padStart(2, "0"));
    setEditMode((m) => (m === "minute" ? null : "minute"));
  };

  const stepAdjuster = (delta: number) => {
    if (editMode === "year") {
      const ny = Math.max(2020, Math.min(2035, readoutParts.y + delta));
      const nd = Math.min(readoutParts.d, daysInMonth(ny, readoutParts.mo));
      const next = fromLocalParts({ ...readoutParts, y: ny, d: nd, sec: 0 });
      setDraftNumber(String(ny));
      onChangeUnix(next);
    } else if (editMode === "minute") {
      const next = valueUnix + delta * 60;
      const np = toLocalParts(next);
      setDraftNumber(String(np.mi).padStart(2, "0"));
      onChangeUnix(next);
    }
  };

  const commitDraftNumber = () => {
    const v = Number(draftNumber.trim());
    if (Number.isFinite(v)) {
      if (editMode === "year") {
        const ny = Math.max(2020, Math.min(2035, Math.round(v)));
        const nd = Math.min(readoutParts.d, daysInMonth(ny, readoutParts.mo));
        onChangeUnix(fromLocalParts({ ...readoutParts, y: ny, d: nd, sec: 0 }));
      } else if (editMode === "minute") {
        const nmi = Math.max(0, Math.min(59, Math.round(v)));
        onChangeUnix(fromLocalParts({ ...readoutParts, mi: nmi, sec: 0 }));
      }
    }
    setEditMode(null);
  };

  const knurlPitch = 6;
  const knurlCount = Math.ceil((bezelW + 24) / knurlPitch);

  return (
    <div ref={hostRef} className="relative w-full select-none" style={{ height: 58 }}>
      <svg
        width={width}
        height={58}
        viewBox={`0 0 ${width} 58`}
        className="block w-full h-full overflow-visible"
      >
        <defs>
          <linearGradient id={`chamfer-fade-${uid}`} x1="0%" y1="0%" x2="100%" y2="0%">
            <stop offset="0%" stopColor="#000000" />
            <stop offset="4.5%" stopColor="#FFFFFF" />
            <stop offset="95.5%" stopColor="#FFFFFF" />
            <stop offset="100%" stopColor="#000000" />
          </linearGradient>
          <mask id={`knurl-aperture-${uid}`}>
            <rect
              x={bezelX + 6}
              y={18.8}
              width={Math.max(20, bezelW - 12)}
              height={20.4}
              rx={2}
              fill={`url(#chamfer-fade-${uid})`}
            />
          </mask>
          <clipPath id={`track-top-clip-${uid}`}>
            <rect x={bezelX + 6} y={18.8} width={Math.max(20, bezelW - 12)} height={10} />
          </clipPath>
          <clipPath id={`track-bot-clip-${uid}`}>
            <rect x={bezelX + 6} y={29.2} width={Math.max(20, bezelW - 12)} height={10} />
          </clipPath>
        </defs>

        {/* Left Role Stamp */}
        <rect
          x={1}
          y={18}
          width={26}
          height={22}
          rx={4}
          fill={roleLabel === "起" ? COCKPIT.panelBg : COCKPIT.frontierFill}
          stroke={roleLabel === "起" ? COCKPIT.axisLine : COCKPIT.frontier}
          strokeWidth={1.1}
        />
        <text
          x={14}
          y={32.8}
          textAnchor="middle"
          fontSize={isEn ? 8.5 : 10.5}
          fontWeight={800}
          fill={roleLabel === "起" ? COCKPIT.fg : COCKPIT.frontier}
        >
          {badgeText}
        </text>

        {/* Top Month Ruler */}
        <g>
          {dateMarks.map((m) => (
            <g
              key={m.key}
              className="cursor-pointer"
              onClick={() => onChangeUnix(m.targetUnix)}
            >
              <line
                x1={m.x}
                y1={13.5}
                x2={m.x}
                y2={17.8}
                stroke={m.major ? COCKPIT.axisLine : COCKPIT.gridMajor}
                strokeWidth={m.major ? 1.1 : 0.85}
              />
              <text
                x={m.x}
                y={11}
                textAnchor="middle"
                fontSize={9.5}
                fontWeight={m.major ? 700 : 500}
                fill={m.major ? COCKPIT.fg : COCKPIT.muted}
                style={{ fontVariantNumeric: "tabular-nums" }}
              >
                {m.text}
              </text>
            </g>
          ))}

          {/* Center Date Readout */}
          <g>
            <rect
              x={midX - 72}
              y={0.5}
              width={144}
              height={15.5}
              rx={3}
              fill={COCKPIT.calloutBg}
              stroke={activeTrack === "date" ? COCKPIT.frontier : COCKPIT.axisLine}
              strokeWidth={activeTrack === "date" ? 1.3 : 0.9}
            />
            <g className="cursor-pointer" onClick={openYearAdjuster}>
              <text
                x={midX - 64}
                y={11.5}
                fontSize={10}
                fontWeight={800}
                fill={COCKPIT.frontier}
                style={{ fontVariantNumeric: "tabular-nums" }}
              >
                {readoutParts.y}
                {isEn ? "▾" : "年▾"}
              </text>
              <line
                x1={midX - 64}
                y1={13.8}
                x2={midX - 24}
                y2={13.8}
                stroke={COCKPIT.frontier}
                strokeWidth={0.75}
                strokeDasharray="1.5 1.5"
              />
            </g>
            <text
              x={midX + 18}
              y={11.5}
              textAnchor="middle"
              fontSize={10}
              fontWeight={700}
              fill={COCKPIT.fg}
              style={{ fontVariantNumeric: "tabular-nums" }}
            >
              {isEn
                ? `${readoutParts.mo + 1}/${readoutParts.d} ${WEEKDAYS_EN[readoutParts.w]}`
                : `${readoutParts.mo + 1}月${readoutParts.d}日 ${WEEKDAYS_ZH[readoutParts.w]}`}
            </text>
          </g>
        </g>

        {/* Unified Outer Knurled Fader Bezel */}
        <rect
          x={bezelX}
          y={18}
          width={bezelW}
          height={22}
          rx={5}
          fill={COCKPIT.panelBg}
          stroke={activeTrack ? COCKPIT.frontier : COCKPIT.axisLine}
          strokeWidth={1.3}
        />

        {activeTrack === "date" && (
          <rect
            x={bezelX + 1}
            y={18.6}
            width={bezelW - 2}
            height={10.2}
            rx={3}
            fill={COCKPIT.frontierFill}
          />
        )}
        {activeTrack === "time" && (
          <rect
            x={bezelX + 1}
            y={29.2}
            width={bezelW - 2}
            height={10.2}
            rx={3}
            fill={COCKPIT.frontierFill}
          />
        )}

        {/* Pure Vector Diamond Cross-Knurling */}
        <g mask={`url(#knurl-aperture-${uid})`} pointerEvents="none">
          <g clipPath={`url(#track-top-clip-${uid})`}>
            <g transform={`translate(${datePhasePx.toFixed(2)}, 0)`}>
              {Array.from({ length: knurlCount }, (_, i) => {
                const x0 = bezelX - 12 + i * knurlPitch;
                return (
                  <g key={`kd-${i}`}>
                    <line
                      x1={x0}
                      y1={18.5}
                      x2={x0 + 5.6}
                      y2={29}
                      stroke={activeTrack === "date" ? COCKPIT.frontier : COCKPIT.axisLine}
                      strokeWidth={0.8}
                      opacity={activeTrack === "date" ? 0.85 : 0.52}
                    />
                    <line
                      x1={x0 + 5.6}
                      y1={18.5}
                      x2={x0}
                      y2={29}
                      stroke={activeTrack === "date" ? COCKPIT.frontier : COCKPIT.axisLine}
                      strokeWidth={0.8}
                      opacity={activeTrack === "date" ? 0.65 : 0.36}
                    />
                  </g>
                );
              })}
            </g>
          </g>

          <g clipPath={`url(#track-bot-clip-${uid})`}>
            <g transform={`translate(${timePhasePx.toFixed(2)}, 0)`}>
              {Array.from({ length: knurlCount }, (_, i) => {
                const x0 = bezelX - 12 + i * knurlPitch;
                return (
                  <g key={`kt-${i}`}>
                    <line
                      x1={x0}
                      y1={29}
                      x2={x0 + 5.6}
                      y2={39.5}
                      stroke={activeTrack === "time" ? COCKPIT.frontier : COCKPIT.axisLine}
                      strokeWidth={0.8}
                      opacity={activeTrack === "time" ? 0.85 : 0.52}
                    />
                    <line
                      x1={x0 + 5.6}
                      y1={29}
                      x2={x0}
                      y2={39.5}
                      stroke={activeTrack === "time" ? COCKPIT.frontier : COCKPIT.axisLine}
                      strokeWidth={0.8}
                      opacity={activeTrack === "time" ? 0.65 : 0.36}
                    />
                  </g>
                );
              })}
            </g>
          </g>
        </g>

        {/* Machined End-Guard Rim Grooves */}
        {[bezelX + 1.5, bezelX + bezelW - 6.5].map((rx, sideIdx) => (
          <g key={`end-rim-${sideIdx}`} pointerEvents="none">
            <rect
              x={rx}
              y={18.8}
              width={5}
              height={20.4}
              rx={1.5}
              fill={COCKPIT.panelBg}
            />
            {[21, 24, 27, 31, 34, 37].map((gy) => (
              <line
                key={gy}
                x1={rx + 0.8}
                y1={gy}
                x2={rx + 4.2}
                y2={gy}
                stroke={COCKPIT.gridMajor}
                strokeWidth={0.85}
              />
            ))}
          </g>
        ))}

        {/* Inner Parallel Seam */}
        <line
          x1={bezelX + 1}
          y1={29}
          x2={bezelX + bezelW - 1}
          y2={29}
          stroke={COCKPIT.gridMajor}
          strokeWidth={0.85}
          pointerEvents="none"
        />

        {/* Opposite Fader Shadow Marker */}
        {otherShadowX !== null &&
          otherShadowX > bezelX + 8 &&
          otherShadowX < bezelX + bezelW - 8 && (
            <line
              x1={otherShadowX}
              y1={19}
              x2={otherShadowX}
              y2={39}
              stroke={COCKPIT.muted}
              strokeWidth={1.1}
              strokeDasharray="2 2"
              opacity={0.5}
              pointerEvents="none"
            />
          )}

        {/* Center Vernier Hairline */}
        <g pointerEvents="none">
          <line
            x1={midX}
            y1={16.5}
            x2={midX}
            y2={41.5}
            stroke={COCKPIT.frontier}
            strokeWidth={1.4}
          />
          <polygon
            points={`${midX - 2.6},18 ${midX + 2.6},18 ${midX},20.8`}
            fill={COCKPIT.frontier}
          />
          <polygon
            points={`${midX - 2.6},40 ${midX + 2.6},40 ${midX},37.2`}
            fill={COCKPIT.frontier}
          />
        </g>

        {/* Interactive Drag & Wheel Surfaces */}
        <rect
          x={bezelX}
          y={17.5}
          width={bezelW}
          height={11.5}
          fill="transparent"
          className="cursor-ew-resize"
          style={{ touchAction: "none" }}
          onPointerDown={(e) => handleTrackPointerDown("date", e)}
          onPointerMove={handleTrackPointerMove}
          onPointerUp={handleTrackPointerUp}
          onPointerCancel={handleTrackPointerUp}
          onWheel={(e) => handleTrackWheel("date", e)}
        />
        <rect
          x={bezelX}
          y={29}
          width={bezelW}
          height={11.5}
          fill="transparent"
          className="cursor-ew-resize"
          style={{ touchAction: "none" }}
          onPointerDown={(e) => handleTrackPointerDown("time", e)}
          onPointerMove={handleTrackPointerMove}
          onPointerUp={handleTrackPointerUp}
          onPointerCancel={handleTrackPointerUp}
          onWheel={(e) => handleTrackWheel("time", e)}
        />

        {/* Bottom Hour & Day Ruler */}
        <g>
          {timeMarks.map((m) => (
            <g
              key={m.key}
              className="cursor-pointer"
              onClick={() => onChangeUnix(m.targetUnix)}
            >
              <line
                x1={m.x}
                y1={40.2}
                x2={m.x}
                y2={44.2}
                stroke={m.major ? COCKPIT.axisLine : COCKPIT.gridMajor}
                strokeWidth={m.major ? 1.1 : 0.85}
              />
              <text
                x={m.x}
                y={54.5}
                textAnchor="middle"
                fontSize={9.5}
                fontWeight={m.major ? 700 : 500}
                fill={m.major ? COCKPIT.fg : COCKPIT.muted}
                style={{ fontVariantNumeric: "tabular-nums" }}
              >
                {m.text}
              </text>
            </g>
          ))}

          {/* Center Time Readout */}
          <g>
            <rect
              x={midX - (anchorBadge ? 60 : 44)}
              y={42}
              width={anchorBadge ? 120 : 88}
              height={15.5}
              rx={3}
              fill={COCKPIT.calloutBg}
              stroke={activeTrack === "time" ? COCKPIT.frontier : COCKPIT.axisLine}
              strokeWidth={activeTrack === "time" ? 1.3 : 0.9}
            />
            <text
              x={midX - (anchorBadge ? 52 : 36)}
              y={53}
              fontSize={10}
              fontWeight={700}
              fill={COCKPIT.fg}
              style={{ fontVariantNumeric: "tabular-nums" }}
            >
              {String(readoutParts.h).padStart(2, "0")}
              {isEn ? ":" : "时"}
            </text>
            <g className="cursor-pointer" onClick={openMinuteAdjuster}>
              <text
                x={midX - (anchorBadge ? 27 : 11)}
                y={53}
                fontSize={10}
                fontWeight={800}
                fill={COCKPIT.frontier}
                style={{ fontVariantNumeric: "tabular-nums" }}
              >
                {String(readoutParts.mi).padStart(2, "0")}
                {isEn ? "▾" : "分▾"}
              </text>
              <line
                x1={midX - (anchorBadge ? 27 : 11)}
                y1={55.3}
                x2={midX + (anchorBadge ? 2 : 18)}
                y2={55.3}
                stroke={COCKPIT.frontier}
                strokeWidth={0.75}
                strokeDasharray="1.5 1.5"
              />
            </g>
            {anchorBadge && (
              <text
                x={midX + 32}
                y={52.8}
                textAnchor="middle"
                fontSize={9}
                fontWeight={700}
                fill={COCKPIT.frontier}
              >
                · {anchorBadge}
              </text>
            )}
          </g>
        </g>
      </svg>

      {/* Inline Zero-Height-Shift Adjuster */}
      {editMode !== null && (
        <div
          className="absolute inset-x-0 z-20 flex items-center justify-center gap-1 px-2 rounded border"
          style={{
            top: editMode === "year" ? 0 : 40,
            height: 18,
            background: COCKPIT.calloutBg,
            borderColor: COCKPIT.frontier,
          }}
        >
          <span className="text-[10px] font-extrabold mr-0.5" style={{ color: COCKPIT.frontier }}>
            {badgeText}
            {editMode === "year" ? (isEn ? " Y" : "年") : isEn ? " M" : "分"}
          </span>
          {[-10, -5, -1].map((d) => (
            <button
              key={d}
              type="button"
              onClick={() => stepAdjuster(d)}
              className="px-1.5 leading-none h-[14px] rounded text-[9.5px] font-bold font-mono cursor-pointer border"
              style={{
                background: COCKPIT.panelBg,
                borderColor: COCKPIT.gridMajor,
                color: COCKPIT.fg,
              }}
            >
              {d}
            </button>
          ))}
          <input
            type="text"
            inputMode="numeric"
            value={draftNumber}
            onChange={(e) => setDraftNumber(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter") commitDraftNumber();
              else if (e.key === "Escape") setEditMode(null);
            }}
            autoFocus
            className="w-11 h-[14px] px-1 rounded border text-[10px] font-mono font-bold text-center outline-none"
            style={{
              background: COCKPIT.canvasBg,
              borderColor: COCKPIT.axisLine,
              color: COCKPIT.fg,
            }}
          />
          {[1, 5, 10].map((d) => (
            <button
              key={d}
              type="button"
              onClick={() => stepAdjuster(d)}
              className="px-1.5 leading-none h-[14px] rounded text-[9.5px] font-bold font-mono cursor-pointer border"
              style={{
                background: COCKPIT.panelBg,
                borderColor: COCKPIT.gridMajor,
                color: COCKPIT.fg,
              }}
            >
              +{d}
            </button>
          ))}
          <button
            type="button"
            onClick={commitDraftNumber}
            className="px-1.5 leading-none h-[14px] rounded text-[9.5px] font-bold text-[#0E1014] cursor-pointer ml-0.5"
            style={{ background: COCKPIT.frontier }}
          >
            {isEn ? "OK" : "完成"}
          </button>
        </div>
      )}
    </div>
  );
};
