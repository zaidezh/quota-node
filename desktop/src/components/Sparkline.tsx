import React from "react";
import type { SparkPoint } from "../types";

interface SparklineProps {
  points: SparkPoint[];
  color: string;
  width?: number;
  height?: number;
}

export const Sparkline: React.FC<SparklineProps> = ({
  points,
  color,
  width = 116,
  height = 26,
}) => {
  if (!points || points.length < 2) {
    return (
      <svg width={width} height={height} className="shrink-0 opacity-30">
        <line
          x1={2}
          y1={height / 2}
          x2={width - 2}
          y2={height / 2}
          stroke={color}
          strokeWidth={1.2}
          strokeDasharray="2 2"
        />
      </svg>
    );
  }

  const tMin = points[0].t;
  const tMax = Math.max(tMin + 1, points[points.length - 1].t);
  let vMin = Math.min(...points.map((p) => p.v));
  let vMax = Math.max(...points.map((p) => p.v));
  if (vMax - vMin < 1.5) {
    const mid = (vMin + vMax) / 2;
    const isPctScale = vMax <= 100 && vMin >= 0;
    vMin = Math.max(0, mid - 1);
    vMax = isPctScale ? Math.min(100, mid + 1) : mid + 1;
  }
  const padX = 2;
  const padY = 3;
  const w = width - padX * 2;
  const h = height - padY * 2;

  const coords = points.map((p) => {
    const x = padX + ((p.t - tMin) / (tMax - tMin)) * w;
    const y = padY + (1 - (p.v - vMin) / Math.max(0.1, vMax - vMin)) * h;
    return { x, y };
  });

  const lineD = coords
    .map((c, idx) => `${idx === 0 ? "M" : "L"} ${c.x.toFixed(1)} ${c.y.toFixed(1)}`)
    .join(" ");

  const areaD = `${lineD} L ${coords[coords.length - 1].x.toFixed(1)} ${(height - 1).toFixed(1)} L ${coords[0].x.toFixed(1)} ${(height - 1).toFixed(1)} Z`;
  const gradId = `sp-${color.replace(/[^a-zA-Z0-9]/g, "")}`;
  const last = coords[coords.length - 1];

  return (
    <svg
      width={width}
      height={height}
      viewBox={`0 0 ${width} ${height}`}
      className="shrink-0 overflow-visible"
    >
      <defs>
        <linearGradient id={gradId} x1="0" y1="0" x2="0" y2="1">
          <stop offset="0%" stopColor={color} stopOpacity={0.22} />
          <stop offset="100%" stopColor={color} stopOpacity={0.0} />
        </linearGradient>
      </defs>
      <path d={areaD} fill={`url(#${gradId})`} />
      <path
        d={lineD}
        fill="none"
        stroke={color}
        strokeWidth={1.6}
        strokeLinecap="round"
        strokeLinejoin="round"
      />
      <circle cx={last.x} cy={last.y} r={2.2} fill={color} />
    </svg>
  );
};
