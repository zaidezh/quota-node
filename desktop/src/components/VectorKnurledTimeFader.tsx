import React, { useEffect, useId, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { AppLang } from "../types";

export interface CylinderProjectionConfig {
  radiusR: number;
  cameraDistD: number; // D > R
  halfAngleRad: number; // Keep within the visible silhouette, acos(R / D).
}

export const DEFAULT_PROJECTION: CylinderProjectionConfig = {
  radiusR: 1,
  cameraDistD: 8,
  halfAngleRad: Math.PI * 0.46,
};

export interface DateSurfaceConfig {
  halfSpanDays: number;
  daysPerTick: number;
  majorEveryDays: number;
}

export const DEFAULT_DATE_SURFACE: DateSurfaceConfig = {
  halfSpanDays: 15,
  daysPerTick: 1,
  majorEveryDays: 5,
};

export interface VectorKnurledTimeFaderProps {
  roleLabel: "起" | "止";
  valueUnix: number;
  otherUnix: number;
  minUnix?: number;
  maxUnix?: number;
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
  blocked: "#E58E52",
  frontierFill: "rgba(230, 184, 76, 0.14)",
};

const HOUR = 3600;
const DAY = 24 * HOUR;
const GLIDE_SECONDS = 0.27;
const RECOIL_SECONDS = 0.18;
const halfSpan = { date: DEFAULT_DATE_SURFACE.halfSpanDays * DAY, time: 12 * HOUR };
type Track = keyof typeof halfSpan;

function clamp(value: number, min: number, max: number) {
  return Math.max(min, Math.min(max, value));
}

function createProjection(halfWidth: number, config = DEFAULT_PROJECTION) {
  const { radiusR: r, cameraDistD: d, halfAngleRad: angle } = config;
  const p = (theta: number) => (r * Math.sin(theta)) / (d - r * Math.cos(theta));
  const scale = halfWidth / p(angle);
  // Exact derivative at the hairline, in pixels per normalized half-span.
  const centerScale = (scale * angle * r) / (d - r);
  return {
    centerScale,
    x: (fraction: number) => scale * p(angle * fraction),
    light: (fraction: number) => Math.cos(angle * fraction),
  };
}

type Projection = ReturnType<typeof createProjection>;

function localDate(unix: number) {
  return new Date(unix * 1000);
}

function localMidnight(unix: number) {
  return localDate(unix).setHours(0, 0, 0, 0) / 1000;
}

function withDate(unix: number, date: Date) {
  const time = localDate(unix);
  return date.setHours(time.getHours(), time.getMinutes(), 0, 0) / 1000;
}

function shiftDays(unix: number, days: number) {
  const date = localDate(unix);
  date.setDate(date.getDate() + days);
  return withDate(unix, date);
}

function snapTime(unix: number, minutes: number, direction = 0) {
  const step = minutes * 60;
  const offset = localDate(unix).getTimezoneOffset() * 60;
  const grid = (unix - offset) / step;
  const index = direction > 0 ? Math.floor(grid) + 1 : direction < 0 ? Math.ceil(grid) - 1 : Math.round(grid);
  return index * step + offset;
}

interface Mark {
  unix: number;
  x: number;
  labelX: number;
  light: number;
  rank: number;
  label: string;
  minor: boolean;
}

function rulerMarks(
  track: Track, visualUnix: number, dayOrigin: number, projection: Projection,
  midX: number, halfWidth: number, reserve: number, isEn: boolean
) {
  const date = track === "date";
  const span = halfSpan[track];
  const step = date ? DEFAULT_DATE_SURFACE.daysPerTick * DAY : HOUR / 2;
  const origin = date ? dayOrigin : localDate(visualUnix).getTimezoneOffset() * 60;
  const first = Math.ceil((visualUnix - span - origin) / step);
  const last = Math.floor((visualUnix + span - origin) / step);
  const marks: Mark[] = [];
  for (let i = first; i <= last; i++) {
    const unix = origin + i * step;
    const fraction = (unix - visualUnix) / span;
    const minor = !date && i % 2 !== 0;
    if (minor && Math.abs(fraction) >= 0.55) continue;
    // Sample the calendar at noon so DST cannot duplicate or skip a day label.
    const d = localDate(unix + (date ? DAY / 2 : 0));
    const day = d.getDate();
    const month = d.getMonth() + 1;
    const hour = d.getHours();
    let label = "";
    let rank = 0;
    if (date) {
      if (day === 1) {
        const year = String(d.getFullYear()).slice(-2);
        label = month === 1 ? (isEn ? `'${year}` : `${year}年`) : (isEn ? `M${month}` : `${month}月`);
        rank = 3;
      } else if (day <= 25 && day % DEFAULT_DATE_SURFACE.majorEveryDays === 0) {
        label = String(day);
        rank = 2;
      }
    } else if (!minor) {
      if (hour === 0) {
        label = isEn ? `${month}/${day}` : day === 1 ? `${month}月1日` : `${day}日`;
        rank = 3;
      } else if (hour % 3 === 0) {
        label = isEn ? `${hour}h` : `${hour}时`;
        rank = hour % 6 === 0 ? 2 : 1;
      }
    }
    const light = minor ? clamp((0.55 - Math.abs(fraction)) * 5, 0, 1) : projection.light(fraction);
    const x = midX + projection.x(fraction);
    marks.push({ unix, x, labelX: x, label, rank, light, minor });
  }

  // Reserve the readout first, then month/year and midnight labels before smaller divisions.
  const occupied = [{ x: midX, radius: reserve + 4 }];
  const labels = marks.filter((m) => m.label).sort((a, b) => b.rank - a.rank || b.light - a.light);
  for (const mark of labels) {
    const radius = Array.from(mark.label).reduce((w, c) => w + (c.charCodeAt(0) > 127 ? 5 : 3.2), 3);
    // Keep a month or midnight visible even when its tick is right at the rim.
    const limit = halfWidth + 9 - radius;
    mark.labelX = clamp(mark.x, midX - limit, midX + limit);
    if (occupied.some((box) => Math.abs(box.x - mark.labelX) < box.radius + radius)) {
      mark.label = "";
    } else {
      occupied.push({ x: mark.labelX, radius });
    }
  }
  return marks;
}

// A single SVG path per drum. Both ends of each diagonal ride the same arc as the ticks.
function knurlPath(unix: number, span: number, projection: Projection, midX: number) {
  const pitch = 6 / projection.centerScale;
  const phase = ((unix / span) % pitch + pitch) % pitch;
  const x = (u: number) => (midX + projection.x(clamp(u, -1, 1))).toFixed(2);
  let path = "";
  for (let u = -Math.ceil(1 / pitch) * pitch - phase; u < 1; u += pitch) {
    const a = x(u);
    const b = x(u + pitch);
    path += `M${a} 0L${b} 12M${b} 0L${a} 12`;
  }
  return path;
}

interface Drag {
  id: number;
  track: Track;
  startX: number;
  lastX: number;
  x: number;
  startUnix: number;
  fine: boolean;
  moved: boolean;
  overshootPx: number;
  tick?: Mark;
}

interface Motion {
  unix: number;
  target: number;
  strain: number;
  drag: Drag | null;
  glide: { from: number; elapsed: number; blocked: number; confirm?: Track } | null;
  recoil: { from: number; elapsed: number; bump: boolean } | null;
  frame: number | null;
  lastTime: number;
}

function useFaderMotion(
  { valueUnix, minUnix = -Infinity, maxUnix = Infinity, minuteStep = 10,
    onPreviewUnix, onChangeUnix }: VectorKnurledTimeFaderProps,
  projection: Projection
) {
  const bound = (unix: number) => clamp(unix, minUnix, maxUnix);
  const motion = useRef<Motion>({
    unix: bound(valueUnix), target: bound(valueUnix), strain: 0,
    drag: null, glide: null, recoil: null, frame: null, lastTime: 0,
  });
  const [view, setView] = useState({ unix: bound(valueUnix), strain: 0, pulse: 0 });
  const [activeTrack, setActiveTrack] = useState<Track | null>(null);
  const frameCallback = useRef<() => void>(() => {});

  function requestFrame() {
    const m = motion.current;
    if (m.frame !== null) return;
    m.lastTime = performance.now();
    m.frame = requestAnimationFrame(() => frameCallback.current());
  }

  function startSmoothGlide(raw: number, track?: Track) {
    const m = motion.current;
    m.target = bound(raw);
    const blocked = Math.sign(raw - m.target);
    // Re-selecting the current day at the same h:mm confirms the selection in place.
    const confirm = raw === m.unix ? track : undefined;
    m.glide = { from: m.unix, elapsed: 0, blocked, confirm };
    requestFrame();
    return m.target;
  }

  function commit(raw: number, track?: Track) {
    const next = startSmoothGlide(raw, track);
    if (next !== valueUnix) onChangeUnix(next);
    return next;
  }

  function applyDrag(drag: Drag) {
    if (!drag.moved && Math.abs(drag.x - drag.startX) < 2) return;
    drag.moved = true;
    const dx = drag.x - drag.lastX;
    if (!dx) return;
    drag.lastX = drag.x;
    const m = motion.current;
    const fineScale = drag.track === "time" && drag.fine ? Math.max(1, minuteStep) : 1;
    const secondsPerPx = halfSpan[drag.track] / (projection.centerScale * fineScale);
    // Integrate from the clamped position so reversing direction immediately leaves the stop.
    const raw = m.unix - dx * secondsPerPx;
    m.unix = bound(raw);
    const overshoot = raw - m.unix;
    if (overshoot) {
      drag.overshootPx += overshoot / secondsPerPx;
      m.strain = Math.sign(overshoot) * 3 * Math.tanh(Math.abs(drag.overshootPx) / 28);
      m.recoil = null;
    } else if (drag.overshootPx) {
      drag.overshootPx = 0;
      m.recoil = { from: m.strain, elapsed: 0, bump: false };
    }
    onPreviewUnix?.(bound(Math.round(m.unix)));
  }

  function animate() {
    const m = motion.current;
    const now = performance.now();
    const dt = clamp((now - m.lastTime) / 1000, 0.001, 0.05);
    m.lastTime = now;
    let pulse = 0;
    if (m.drag) applyDrag(m.drag);
    if (m.glide) {
      const glide = m.glide;
      glide.elapsed += dt;
      const stationary = glide.from === m.target && !glide.confirm;
      const t = stationary ? 1 : Math.min(1, glide.elapsed / GLIDE_SECONDS);
      if (glide.confirm) pulse = (glide.confirm === "date" ? 1 : -1) * 4 * t * (1 - t);
      m.unix = bound(m.target + (glide.from - m.target) * (1 - t) ** 3);
      if (t === 1) {
        m.glide = null;
        if (glide.blocked) m.recoil = { from: glide.blocked * 3, elapsed: 0, bump: true };
      }
    }
    if (m.recoil) {
      const recoil = m.recoil;
      recoil.elapsed += dt;
      const t = Math.min(1, recoil.elapsed / RECOIL_SECONDS);
      // A blocked click loads the spring on impact. A released drag is already loaded.
      const weight = recoil.bump
        ? 6.75 * t * (1 - t) ** 2
        : (1 + 6 * t) * Math.exp(-6 * t) * (1 - t);
      m.strain = t === 1 ? 0 : recoil.from * weight;
      if (t === 1) m.recoil = null;
    }
    setView({ unix: m.unix, strain: m.strain, pulse });
    m.frame = m.glide || m.recoil ? requestAnimationFrame(() => frameCallback.current()) : null;
  }

  // Pending frames always see the latest bounds, callbacks and measured geometry.
  useLayoutEffect(() => { frameCallback.current = animate; });
  useLayoutEffect(() => {
    const m = motion.current;
    m.unix = bound(m.unix);
    if (!m.drag && m.target !== bound(valueUnix)) startSmoothGlide(valueUnix);
  }, [valueUnix, minUnix, maxUnix]);

  useEffect(() => () => {
    const m = motion.current;
    if (m.frame !== null) cancelAnimationFrame(m.frame);
    m.frame = null;
  }, []);

  function selectMark(track: Track, mark: Mark) {
    const target = track === "date"
      ? withDate(motion.current.unix, localDate(mark.unix + DAY / 2))
      : mark.unix;
    commit(target, track);
  }

  function pointerDown(track: Track, marks: Mark[], e: React.PointerEvent<SVGRectElement>) {
    const m = motion.current;
    if (e.button !== 0 || m.drag) return;
    e.preventDefault();
    e.currentTarget.setPointerCapture(e.pointerId);
    const svg = e.currentTarget.ownerSVGElement!;
    const rect = svg.getBoundingClientRect();
    const x = (e.clientX - rect.left) * svg.viewBox.baseVal.width / rect.width + m.strain;
    const nearest = marks.reduce((a, b) => Math.abs(a.x - x) < Math.abs(b.x - x) ? a : b);
    m.glide = null;
    m.drag = {
      id: e.pointerId, track, startX: e.clientX, lastX: e.clientX, x: e.clientX,
      startUnix: m.unix, fine: e.shiftKey, moved: false, overshootPx: 0,
      tick: Math.abs(nearest.x - x) <= 6 ? nearest : undefined,
    };
    setActiveTrack(track);
  }

  function pointerMove(e: React.PointerEvent<SVGRectElement>) {
    const drag = motion.current.drag;
    if (!drag || drag.id !== e.pointerId) return;
    drag.x = e.clientX;
    drag.fine = e.shiftKey;
    requestFrame();
  }

  function pointerUp(e: React.PointerEvent<SVGRectElement>) {
    const m = motion.current;
    const drag = m.drag;
    if (!drag || drag.id !== e.pointerId) return;
    const released = e.type === "pointerup";
    if (released) {
      if (drag.x !== e.clientX) drag.fine = e.shiftKey;
      drag.x = e.clientX;
      applyDrag(drag);
    }
    m.drag = null;
    setActiveTrack(null);
    onPreviewUnix?.(null);
    if (drag.overshootPx) m.recoil = { from: m.strain, elapsed: 0, bump: false };
    if (!released || !drag.moved) {
      if (released && drag.tick) selectMark(drag.track, drag.tick);
      else startSmoothGlide(valueUnix);
      return;
    }

    let next = m.unix;
    if (next !== minUnix && next !== maxUnix) {
      next = drag.track === "date"
        ? shiftDays(drag.startUnix, Math.round((next - drag.startUnix) / DAY))
        : snapTime(next, drag.fine ? 1 : minuteStep);
    }
    commit(next);
  }

  function wheel(track: Track, e: WheelEvent) {
    const m = motion.current;
    if (m.drag || !e.deltaY) return;
    const dir = e.deltaY < 0 ? 1 : -1;
    commit(track === "date" ? shiftDays(m.target, dir) : snapTime(m.target, e.shiftKey ? 1 : minuteStep, dir));
  }

  return {
    visualUnix: bound(view.unix), wallStrainPx: view.strain, activeTrack, pulse: view.pulse,
    commit, selectMark, pointerDown, pointerMove, pointerUp, wheel,
  };
}

export const VectorKnurledTimeFader: React.FC<VectorKnurledTimeFaderProps> = (props) => {
  const { roleLabel, valueUnix, otherUnix, anchorBadge, lang } = props;
  const isEn = lang === "en";
  const uid = useId();
  const badgeText = isEn ? (roleLabel === "起" ? "FROM" : "TO") : roleLabel;
  const hostRef = useRef<HTMLDivElement>(null);
  const [width, setWidth] = useState(360);
  const [dayOrigin] = useState(() => localMidnight(valueUnix));
  const [editMode, setEditMode] = useState<"year" | "minute" | null>(null);
  const [draftNumber, setDraftNumber] = useState("");

  const bezelX = isEn ? 37 : 32;
  const bezelW = Math.max(120, width - bezelX - 4);
  const midX = bezelX + bezelW / 2;
  const halfWidth = bezelW / 2 - 12;
  const projection = useMemo(() => createProjection(halfWidth), [halfWidth]);
  const motion = useFaderMotion(props, projection);
  const { activeTrack, visualUnix, wallStrainPx } = motion;
  const hairline = wallStrainPx ? COCKPIT.blocked : COCKPIT.frontier;
  const readout = localDate(visualUnix);
  const badgeExtra = anchorBadge ? (isEn ? 42 : Math.max(34, anchorBadge.length * 10 + 14)) : 0;
  const timeReserve = (isEn ? 46 : 56) + badgeExtra / 2;

  const wheelRef = useRef(motion.wheel);
  useLayoutEffect(() => { wheelRef.current = motion.wheel; });
  useLayoutEffect(() => {
    const host = hostRef.current!;
    const sync = () => {
      const w = Math.floor(host.getBoundingClientRect().width);
      if (w > 120) setWidth(w);
    };
    sync();
    const observer = new ResizeObserver(sync);
    observer.observe(host);
    // Non-passive so the dashboard stays put during a wheel scrub.
    const wheel = (e: WheelEvent) => {
      const track = (e.target as Element).closest("[data-track]")?.getAttribute("data-track");
      if (track === "date" || track === "time") {
        e.preventDefault();
        wheelRef.current(track, e);
      }
    };
    host.addEventListener("wheel", wheel, { passive: false });
    return () => {
      observer.disconnect();
      host.removeEventListener("wheel", wheel);
    };
  }, []);

  function showAdjuster(mode: "year" | "minute") {
    const d = localDate(valueUnix);
    setDraftNumber(mode === "year" ? String(d.getFullYear()) : String(d.getMinutes()).padStart(2, "0"));
    setEditMode(editMode === mode ? null : mode);
  }

  function adjust(number: number, relative: boolean) {
    const d = localDate(valueUnix);
    if (editMode === "year") {
      const year = clamp(number + (relative ? d.getFullYear() : 0), 2020, 2035);
      const lastDay = new Date(year, d.getMonth() + 1, 0).getDate();
      d.setFullYear(year, d.getMonth(), Math.min(d.getDate(), lastDay));
      d.setSeconds(0, 0);
    } else if (relative) {
      d.setTime(d.getTime() + number * 60000);
    } else {
      d.setMinutes(clamp(number, 0, 59), 0, 0);
    }
    const result = localDate(motion.commit(d.getTime() / 1000));
    setDraftNumber(editMode === "year" ? String(result.getFullYear()) : String(result.getMinutes()).padStart(2, "0"));
  }

  function commitDraftNumber() {
    const v = Number(draftNumber);
    if (draftNumber.trim() && Number.isFinite(v)) adjust(Math.round(v), false);
    setEditMode(null);
  }

  function renderSurface(track: Track) {
    const upper = track === "date";
    const y = upper ? 19.5 : 32.5;
    const active = activeTrack === track;
    const marks = rulerMarks(track, visualUnix, dayOrigin, projection, midX, halfWidth, upper ? 72 : timeReserve, isEn);
    const shadow = (otherUnix - visualUnix) / halfSpan[track];
    const shadowX = midX + projection.x(clamp(shadow, -1, 1));
    return (
      <g data-track={track}>
        <rect x={midX - halfWidth} y={y} width={2 * halfWidth} height={12} fill={`url(#metal-${uid})`} />
        <path
          d={knurlPath(visualUnix, halfSpan[track], projection, midX)}
          transform={`translate(0 ${y})`}
          stroke={active ? COCKPIT.frontier : COCKPIT.muted}
          strokeWidth={0.75}
          opacity={active ? 0.56 : 0.38}
        />
        <rect x={midX - halfWidth} y={y} width={2 * halfWidth} height={12} fill={`url(#shade-${uid})`} />
        {marks.map((mark) => {
          const prominent = mark.rank >= 2;
          const length = mark.minor ? 3 : mark.rank === 3 ? 11 : prominent ? 9 : 6;
          const edge = upper ? y : y + 12;
          const direction = upper ? 1 : -1;
          const start = edge - direction * (mark.minor ? 0 : prominent ? 5 : 2.5);
          return (
            <g key={mark.unix} transform={`translate(${mark.x} 0)`}>
              <path
                d={`M0 ${start}V${edge + direction * length}`}
                stroke={prominent ? COCKPIT.fg : "#B6C0D0"}
                strokeWidth={prominent ? 1.25 : 0.9}
                opacity={mark.minor ? 0.45 * mark.light : (0.23 + 0.77 * mark.light) * (prominent ? 1 : 0.75)}
              />
              {mark.label && (
                <text
                  x={mark.labelX - mark.x}
                  y={upper ? 11.5 : 60}
                  textAnchor="middle"
                  fontSize={9.5}
                  fontWeight={prominent ? 700 : 500}
                  fill={mark.rank === 3 ? COCKPIT.fg : "#B6C0D0"}
                  opacity={0.6 + 0.4 * mark.light}
                  className="cursor-pointer"
                  onClick={() => motion.selectMark(track, mark)}
                >
                  {mark.label}
                </text>
              )}
            </g>
          );
        })}
        {(upper || Math.abs(shadow) <= 1) && (
          <path
            d={`M${shadowX} ${y}v12`}
            stroke={COCKPIT.fg}
            strokeWidth={1.25}
            strokeDasharray="2 2"
            opacity={Math.abs(shadow) > 1 ? 0.35 : 0.6}
          />
        )}
        <rect
          x={bezelX}
          y={upper ? 14 : 32}
          width={bezelW}
          height={18}
          fill="transparent"
          className="cursor-ew-resize"
          style={{ touchAction: "none" }}
          onPointerDown={(e) => motion.pointerDown(track, marks, e)}
          onPointerMove={motion.pointerMove}
          onPointerUp={motion.pointerUp}
          onPointerCancel={motion.pointerUp}
          onLostPointerCapture={motion.pointerUp}
        />
      </g>
    );
  }

  return (
    <div ref={hostRef} className="relative w-full select-none font-sans tabular-nums" style={{ height: 64 }}>
      <svg width={width} height={64} viewBox={`0 0 ${width} 64`} className="block w-full h-full overflow-visible">
        <defs>
          <linearGradient id={`metal-${uid}`} x2="0%" y2="100%">
            <stop stopColor="#252D3B" />
            <stop offset="18%" stopColor="#394354" />
            <stop offset="55%" stopColor="#222A36" />
            <stop offset="100%" stopColor={COCKPIT.canvasBg} />
          </linearGradient>
          <linearGradient id={`shade-${uid}`}>
            <stop stopColor={COCKPIT.canvasBg} stopOpacity={0.92} />
            <stop offset="30%" stopColor={COCKPIT.canvasBg} stopOpacity={0.08} />
            <stop offset="70%" stopColor={COCKPIT.canvasBg} stopOpacity={0.08} />
            <stop offset="100%" stopColor={COCKPIT.canvasBg} stopOpacity={0.92} />
          </linearGradient>
        </defs>

        <rect
          x={1} y={20} width={bezelX - 6} height={24} rx={4}
          fill={roleLabel === "起" ? COCKPIT.panelBg : COCKPIT.frontierFill}
          stroke={roleLabel === "起" ? COCKPIT.axisLine : COCKPIT.frontier}
        />
        <text
          x={bezelX / 2 - 2} y={35.5} textAnchor="middle"
          fontSize={isEn ? 8.5 : 10.5} fontWeight={800}
          fill={roleLabel === "起" ? COCKPIT.fg : COCKPIT.frontier}
        >
          {badgeText}
        </text>

        {/* The whole assembly flexes at a stop. Its phases remain pinned to the limit. */}
        <g transform={`translate(${-wallStrainPx} 0)`}>
          <rect
            x={bezelX} y={18.5} width={bezelW} height={27} rx={5}
            fill={COCKPIT.panelBg} stroke={activeTrack ? COCKPIT.frontier : COCKPIT.axisLine}
          />
          {renderSurface("date")}
          {renderSurface("time")}
          <path d={`M${bezelX + 1} 32h${bezelW - 2}`} stroke={COCKPIT.canvasBg} pointerEvents="none" />
          {[-1, 1].map((side) => {
            const blocked = Math.sign(wallStrainPx) === side;
            return (
              <g key={side} transform={`translate(${midX + side * (bezelW / 2 - 6)} 0)`} pointerEvents="none">
                <rect
                  x={-3.5} y={20} width={7} height={24} rx={2}
                  fill={COCKPIT.calloutBg} stroke={blocked ? COCKPIT.blocked : COCKPIT.gridMajor}
                />
                {[23, 26, 29, 35, 38, 41].map((gy) => (
                  <path key={gy} d={`M-2 ${gy}h4`} stroke={blocked ? COCKPIT.blocked : COCKPIT.axisLine} />
                ))}
              </g>
            );
          })}
        </g>

        <g pointerEvents="none">
          <path d={`M${midX} 16.5V47.5`} stroke={hairline} strokeWidth={1.5} />
          <path d={`M${midX - 3} 18h6l-3 4z M${midX - 3} 46h6l-3 -4z`} fill={hairline} />
        </g>

        <g data-track="date">
          <rect
            x={midX - 72} y={0.5} width={144} height={16} rx={3}
            fill={COCKPIT.calloutBg}
            stroke={activeTrack === "date" || motion.pulse > 0 ? COCKPIT.frontier : COCKPIT.axisLine}
          />
          <rect x={midX - 72} y={0.5} width={144} height={16} rx={3} fill={COCKPIT.frontier} opacity={Math.max(0, motion.pulse) * 0.25} />
          <g className="cursor-pointer" onClick={() => showAdjuster("year")}>
            <text x={midX - 64} y={12} fontSize={10} fontWeight={800} fill={COCKPIT.frontier}>
              {readout.getFullYear()}{isEn ? "▾" : "年▾"}
            </text>
            <path d={`M${midX - 64} 14h40`} stroke={COCKPIT.frontier} strokeWidth={0.75} strokeDasharray="1.5 1.5" />
          </g>
          <text x={midX + 20} y={12} textAnchor="middle" fontSize={10} fontWeight={700} fill={COCKPIT.fg}>
            {isEn
              ? `${readout.getMonth() + 1}/${readout.getDate()} ${WEEKDAYS_EN[readout.getDay()]}`
              : `${readout.getMonth() + 1}月${readout.getDate()}日 ${WEEKDAYS_ZH[readout.getDay()]}`}
          </text>
        </g>
        <g data-track="time" transform={`translate(${midX - timeReserve} 47.5)`}>
          <rect
            width={timeReserve * 2} height={16} rx={3}
            fill={COCKPIT.calloutBg}
            stroke={activeTrack === "time" || motion.pulse < 0 ? COCKPIT.frontier : COCKPIT.axisLine}
          />
          <rect width={timeReserve * 2} height={16} rx={3} fill={COCKPIT.frontier} opacity={Math.max(0, -motion.pulse) * 0.25} />
          <text x={8} y={11} fontSize={10} fontWeight={700} fill={COCKPIT.fg}>
            {String(readout.getHours()).padStart(2, "0")}{isEn ? ":" : "时"}
          </text>
          <g className="cursor-pointer" onClick={() => showAdjuster("minute")}>
            <text x={isEn ? 26 : 31} y={11} fontSize={10} fontWeight={800} fill={COCKPIT.frontier}>
              {String(readout.getMinutes()).padStart(2, "0")}{isEn ? "▾" : "分▾"}
            </text>
            <path d={`M${isEn ? 26 : 31} 13.5h${isEn ? 21 : 28}`} stroke={COCKPIT.frontier} strokeWidth={0.75} strokeDasharray="1.5 1.5" />
          </g>
          <text x={isEn ? 49 : 62} y={11} fontSize={10} fontWeight={600} fill={COCKPIT.muted}>
            {isEn ? `:${String(readout.getSeconds()).padStart(2, "0")}` : `${String(readout.getSeconds()).padStart(2, "0")}秒`}
          </text>
          {anchorBadge && (
            <text x={timeReserve * 2 - badgeExtra / 2 - 2} y={11} textAnchor="middle" fontSize={9} fontWeight={700} fill={COCKPIT.frontier}>
              · {anchorBadge}
            </text>
          )}
        </g>
      </svg>

      {/* Inline Zero-Height-Shift Adjuster */}
      {editMode !== null && (
        <div
          className="absolute inset-x-0 z-20 flex items-center justify-center gap-1 px-2 rounded border"
          style={{
            top: editMode === "year" ? 0 : 46,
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
              onClick={() => adjust(d, true)}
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
              onClick={() => adjust(d, true)}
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
