import assert from "node:assert/strict";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { createServer } from "vite";
import {
  buildCodexStepPoints,
  buildContinuousCodexSeries,
  isSeriesBreak,
} from "../src/chartSeries.ts";

for (const [reason, official] of [["cloud burn", 65], ["reset", 100]]) {
  test(`Codex holds its estimate until an official ${reason} after hours idle`, () => {
    const points = buildContinuousCodexSeries([
      { t: 100, kind: "debit", codexSmoothPct: 80.5 },
      { t: 3600, kind: "agy_poll", codexSmoothPct: null },
      { t: 7300, kind: "server_step", codexSmoothPct: official },
      { t: 7310, kind: "debit", codexSmoothPct: official - 0.1 },
    ]);
    assert.deepEqual(points, [
      { t: 100, v: 80.5 },
      { t: 7300, v: 80.5 },
      { t: 7300, v: official },
      { t: 7310, v: official - 0.1 },
    ]);
    for (let i = 1; i < points.length; i++) {
      const a = points[i - 1];
      const b = points[i];
      assert.equal(isSeriesBreak(b.t - a.t, b.v - a.v, true), false);
    }
  });
}

test("an AGY poll one second before confirmation preserves the Codex snap in both SVG modes", async (t) => {
  const series = [
    { t: 100, kind: "debit", codexSmoothPct: 80, codexServerPct: 80 },
    { t: 7299, kind: "agy_poll", codexSmoothPct: 80, codexServerPct: 80 },
    { t: 7300, kind: "server_step", codexSmoothPct: 65, codexServerPct: 65 },
  ];
  assert.deepEqual(buildContinuousCodexSeries(series), [
    { t: 100, v: 80 }, { t: 7299, v: 80 }, { t: 7300, v: 80 }, { t: 7300, v: 65 },
  ]);
  const server = await createServer({
    root: fileURLToPath(new URL("../", import.meta.url)),
    configFile: false,
    server: { middlewareMode: true, hmr: false, ws: false, watch: null },
    optimizeDeps: { noDiscovery: true },
  });
  t.after(() => server.close());
  const { QuotaChart } = await server.ssrLoadModule("/src/components/QuotaChart.tsx");
  const pool = { remPct: null, ratePctPerH: 0, resetUnix: null };
  for (const viewMode of ["buckets", "overlay"]) {
    const svg = renderToStaticMarkup(createElement(QuotaChart, {
      series, viewMode, axisMode: "unified", density: "std", autoZoom: false, show5h: false,
      rangeFrom: 100, rangeTo: 7300, nowUnix: 7300,
      pools: {
        codex: { ...pool, name: "Codex", remPct: 65 },
        gemini: { ...pool, name: "Gemini" },
        claude: { ...pool, name: "Claude" },
      },
    }));
    const path = svg.match(/<path d="([^"]+)"[^>]*stroke="#4EA8DE"/)?.[1];
    assert.ok(path, viewMode);
    const knots = path.split(" ").map(cmd => [cmd[0], ...cmd.slice(1).split(",").map(Number)]);
    assert.deepEqual(knots.map(k => k[0]), ["M", "L", "L", "L"], viewMode);
    const [start, poll, hold, snap] = knots;
    assert.equal(start[2], poll[2]);
    assert.equal(poll[2], hold[2]);
    assert.equal(hold[1], snap[1]);
    assert.ok(snap[2] > hold[2], viewMode);
  }
});

test("short gaps snap while tiny corrections and local debits keep their original points", () => {
  const series = [
    { t: 0, kind: "server_step", codexSmoothPct: 80 },
    { t: 60, kind: "server_step", codexSmoothPct: 79 },
    { t: 121, kind: "server_step", codexSmoothPct: 78.96 },
    { t: 400, kind: "debit", codexSmoothPct: 78 },
  ];
  assert.deepEqual(buildContinuousCodexSeries(series), [
    { t: 0, v: 80 }, { t: 60, v: 80 }, { t: 60, v: 79 },
    { t: 121, v: 78.96 }, { t: 400, v: 78 },
  ]);
});

test("unsorted history stays intact and a stale live anchor cannot reverse the staircase", () => {
  const series = [
    { t: 600, kind: "server_step", codexServerPct: 50, codexSmoothPct: 50 },
    { t: 200, kind: "server_step", codexServerPct: 65, codexSmoothPct: 65 },
    { t: 100, kind: "server_step", codexServerPct: 80, codexSmoothPct: 80 },
  ];
  assert.deepEqual(buildContinuousCodexSeries(series), [
    { t: 100, v: 80 }, { t: 200, v: 80 }, { t: 200, v: 65 },
    { t: 600, v: 65 }, { t: 600, v: 50 },
  ]);
  for (const lastAnchorTs of [100, 199, 200, 300, null, undefined]) {
    assert.deepEqual(buildCodexStepPoints(series, 150, 500, 400, 80, lastAnchorTs), [
      { t: 150, v: 80 }, { t: 200, v: 65 },
      { t: 400, v: lastAnchorTs != null && lastAnchorTs < 200 ? 65 : 80 },
    ]);
  }
  assert.deepEqual(series.map(p => p.t), [600, 200, 100]);
});

test("Codex staircase reaches now with the official live or last known value", () => {
  const series = [
    { t: 100, codexServerPct: 80 },
    { t: 200, codexServerPct: 79 },
    { t: 300, codexServerPct: 79, codexSmoothPct: 78.6 },
  ];
  for (const live of [null, 0, 78, 100]) {
    assert.deepEqual(buildCodexStepPoints(series, 150, 50000, 40000, live), [
      { t: 150, v: 80 },
      { t: 200, v: 79 },
      { t: 40000, v: live ?? 79 },
    ]);
  }
  assert.deepEqual(buildCodexStepPoints(series, 150, 180, 40000, 100), [
    { t: 150, v: 80 },
    { t: 180, v: 80 },
  ]);
});
