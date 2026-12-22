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

test("unlinked buckets share height by cost without adding calls or concurrency", async (t) => {
  const server = await createServer({
    root: fileURLToPath(new URL("../", import.meta.url)),
    configFile: false,
    server: { middlewareMode: true, hmr: false, ws: false, watch: null },
    optimizeDeps: { noDiscovery: true },
  });
  t.after(() => server.close());
  const { aggregatePoolBuckets, unlinkedFraction, QuotaChart } =
    await server.ssrLoadModule("/src/components/QuotaChart.tsx");
  const cloud = { t: 120, pool: "codex", model: "__unlinked__", bp: 75, dur: 3600 };
  const call = { ...cloud, model: "gpt-5", bp: 25, dur: 30 };
  const events = [cloud, call, { ...cloud, t: 240, unlinked: true, model: "unknown" }];
  const { buckets, families, maxConc, totalCalls } = aggregatePoolBuckets(events, "codex", 0, 240, 60);
  assert.equal(buckets.length, 2);
  assert.equal(totalCalls, 1);
  assert.equal(families.length, 1);
  assert.equal(maxConc, 1);
  assert.equal(buckets[0].concurrency, 0.5);
  assert.equal(buckets[1].calls, 0);
  assert.equal(buckets[1].concurrency, 0);
  assert.deepEqual(buckets.map(unlinkedFraction), [0.75, 1]);
  assert.equal(unlinkedFraction({ ...buckets[0], knownBp: 0 }), 0.85);
  assert.equal(unlinkedFraction({ ...buckets[0], knownBp: 1000 }), 0.15);
  const pool = { remPct: null, ratePctPerH: 0, resetUnix: null };
  for (const lang of ["zh", "en"]) {
    const svg = renderToStaticMarkup(createElement(QuotaChart, {
      series: [], bucketEvents: events, lang, viewMode: "buckets", axisMode: "unified",
      density: "fine", autoZoom: false, show5h: false, rangeFrom: 0, rangeTo: 240, nowUnix: 240,
      pools: {
        codex: { ...pool, name: "Codex" }, gemini: { ...pool, name: "Gemini" },
        claude: { ...pool, name: "Claude" },
      },
    }));
    assert.ok(svg.includes(lang === "en" ? "☁ Unlinked" : "☁ 未关联"));
    assert.ok(svg.includes('fill="url(#'));
    assert.ok(!svg.includes("__unlinked__"));
  }
});

test("five-point resets survive fraction-to-percent rounding", () => {
  const jump = 0.57 * 100 - 0.52 * 100;
  for (const codex of [false, true]) {
    assert.equal(isSeriesBreak(60, 4.9999, codex), false);
    assert.equal(isSeriesBreak(60, 5, codex), true);
    assert.equal(isSeriesBreak(60, jump, codex), true);
  }
  assert.equal(isSeriesBreak(0, jump, true), false);
});

test("activity-only reset lanes clip current stripes and fit long family labels", async (t) => {
  const server = await createServer({
    root: fileURLToPath(new URL("../", import.meta.url)),
    configFile: false,
    server: { middlewareMode: true, hmr: false, ws: false, watch: null },
    optimizeDeps: { noDiscovery: true },
  });
  t.after(() => server.close());
  const { QuotaChart } = await server.ssrLoadModule("/src/components/QuotaChart.tsx");
  const nowUnix = 1_000_000;
  const pool = { remPct: null, ratePctPerH: 0, resetUnix: nowUnix + 302400 };
  const cloud = { t: nowUnix - 1, pool: "claude", model: "__unlinked__", bp: 50, dur: 300 };
  const alias = "Very long family name ".repeat(10).trim();
  for (const axisMode of ["reset_split", "reset_align"]) {
    const props = {
      series: [], lang: "en", viewMode: "buckets", axisMode, bucketEvents: [cloud],
      density: "std", autoZoom: false, show5h: false, rangeFrom: 0, rangeTo: nowUnix, nowUnix,
      pools: {
        codex: { ...pool, name: "Codex" }, gemini: { ...pool, name: "Gemini" },
        claude: { ...pool, name: "Claude" },
      },
    };
    const render = extras => renderToStaticMarkup(createElement(QuotaChart, { ...props, ...extras }));
    const svg = render({});
    assert.ok(svg.includes("☁ Unlinked"));
    const stripe = svg.match(/<rect x="([^"]+)" y="[^"]+" width="([^"]+)" height="[^"]+" fill="url\(#/);
    assert.ok(stripe);
    // Mid-cycle now falls halfway across the 898px plot, after its 46px left inset.
    assert.ok(+stripe[1] < 495 && +stripe[1] + +stripe[2] <= 495);
    assert.ok(!render({ viewMode: "overlay" }).includes("<svg"));
    const mixed = render({
      bucketEvents: [cloud, { ...cloud, model: "opus" }],
      modelAliases: { opus: alias },
    });
    assert.ok(mixed.includes("Very long") && mixed.includes("…") && !mixed.includes(alias));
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
