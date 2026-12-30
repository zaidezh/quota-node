import assert from "node:assert/strict";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { createServer } from "vite";
import { predictions, windowLabel } from "../src/forecast.ts";

test("canonical forecasts preserve null, zero, reference labels and unit boundaries", () => {
  const old = { remPct: 80, rateSustained: 12, rate6h: 2, rate1h: 1, rateLive: 450 };
  assert.equal(predictions(old, false).rate, 12);
  assert.equal(predictions(old, false).reference, "6h");
  assert.equal(predictions({ rate1h: 1 }, false).reference, "1h");
  for (const value of [0, null]) {
    const f = predictions({ ...old, rateWindow: value, rateTrend: value }, false);
    assert.equal(f.rate, value);
    assert.equal(f.trend, value);
    assert.equal(f.reference, null);
  }
  const pool = { ...old, rateWindow: 3, etaWindowHours: null, paceWindowRatio: 0,
    rateTrend: 4, creditsRateWindow: 25, creditsRateTrend: 15, creditsEtaWindowHours: 2,
    forecast: { unit: "pct_per_hour", window: { confidence: "low" } } };
  assert.equal(predictions(pool, false).low, true);
  assert.equal(predictions(pool, false).eta, null);
  assert.equal(predictions(pool, false).ratio, 0);
  assert.equal(predictions(pool, true).low, false);
  assert.equal(predictions(pool, true).rate, 25);
  assert.equal(predictions(pool, true).trend, 15);
  assert.equal(predictions(pool, true).eta, 2);
  assert.deepEqual([60,300,900,1800,3600,21600,123].map(windowLabel),
    ["1m","5m","15m","30m","1h","6h","123s"]);
});
import {
  fmtCreditsAxis,
  fmtCreditsHero,
  fmtCreditsRate,
  fmtCreditsRateCompact,
  isPoolCreditsMode,
} from "../src/creditsFormat.ts";
import {
  buildCodexCreditsSeries,
  buildCodexStepPoints,
  isCreditsSeriesBreak,
  shouldAutoUseCreditsAxis,
} from "../src/chartSeries.ts";

test("credits formatting renders crisp cr hero, axis, and -cr speed labels", () => {
  assert.equal(fmtCreditsHero(5331.82), "5332cr");
  assert.equal(fmtCreditsHero(99.4), "99.4cr");
  assert.equal(fmtCreditsHero(4.82), "4.82cr");
  assert.equal(fmtCreditsRate(842.4, true), "-842cr/h");
  assert.equal(fmtCreditsRate(12400, true), "-12.4kcr/h");
  assert.equal(fmtCreditsRate(8.6, true), "-8.6cr/h");
  assert.equal(fmtCreditsRate(0.01, true), "0cr/h");
  assert.equal(fmtCreditsRateCompact(842.4), "-842cr");
  assert.equal(fmtCreditsRateCompact(12400), "-12.4kcr");
  assert.equal(fmtCreditsAxis(5332), "5332cr");
  assert.equal(fmtCreditsAxis(10500), "10.5k");
});

test("credits mode honors explicit false, infers when omitted, and exits on reset", () => {
  const base = {
    id: "codex-gpt",
    label: "GPT (Codex)",
    shortTag: "GPT",
    bgBase: "#1E304F",
    bgFill: "#254D8A",
    edgeColor: "#60A5FA",
    accent: "#3B82F6",
    remPct: 0,
    credits: 5331.82,
    sparkline: [],
  };
  assert.equal(isPoolCreditsMode(base), true);
  assert.equal(isPoolCreditsMode({ ...base, creditsMode: true }), true);
  assert.equal(isPoolCreditsMode({ ...base, creditsMode: false }), false);
  assert.equal(isPoolCreditsMode({ ...base, remPct: 99.0, creditsMode: false }), false);
  assert.equal(isPoolCreditsMode({ ...base, remPct: 0, credits: 0, creditsMode: false }), false);
});

test("credits series break uses exact hundredths and historical auto-switch respects viewport", () => {
  // P1-8 exact float subtraction 300.03 - 100.03 = 199.99999999999997
  assert.equal(isCreditsSeriesBreak(60, 300.03 - 100.03), true);
  assert.equal(isCreditsSeriesBreak(60, 49.99), false);
  assert.equal(isCreditsSeriesBreak(60, 50.0), true);
  // P1-13: live credits mode must NOT override a purely past percentage window
  assert.equal(
    shouldAutoUseCreditsAxis(
      [{ t: 100, v: 89 }, { t: 200, v: 84 }],
      [{ t: 100, v: 5332 }, { t: 200, v: 5332 }],
      true,
      5332,
      false
    ),
    false
  );
  // P1-14: small 0.20cr burn inside exhausted historical window DOES switch
  assert.equal(
    shouldAutoUseCreditsAxis(
      [{ t: 100, v: 0 }, { t: 200, v: 0 }],
      [{ t: 100, v: 110.0 }, { t: 200, v: 109.8 }],
      false,
      109.8,
      false
    ),
    true
  );
});

test("QuotaChart forecast hits zero at exhaustion timestamp and single-point credits still render", async (t) => {
  const server = await createServer({
    root: fileURLToPath(new URL("../", import.meta.url)),
    configFile: false,
    server: { middlewareMode: true, hmr: false, ws: false, watch: null },
    optimizeDeps: { noDiscovery: true },
  });
  t.after(() => server.close());
  const { QuotaChart } = await server.ssrLoadModule("/src/components/QuotaChart.tsx");
  const emptyPool = { remPct: null, ratePctPerH: 0, resetUnix: null };

  // P1-15 & P1-16: 1 point at t=0, 100cr, burning 100cr/h over 4h horizon -> hits 0 at t=3600 (1/4 across plot)
  const svg = renderToStaticMarkup(
    createElement(QuotaChart, {
      series: [{ t: 0, kind: "server_step", codexSmoothPct: 0, codexCredits: 100 }],
      viewMode: "buckets",
      axisMode: "unified",
      density: "std",
      autoZoom: false,
      show5h: false,
      rangeFrom: 0,
      rangeTo: 14400,
      nowUnix: 0,
      lang: "en",
      pools: {
        codex: {
          name: "Codex",
          remPct: 0,
          ratePctPerH: 0,
          resetUnix: 14400,
          credits: 100,
          creditsMode: true,
          creditsRatePerH: 100,
          creditPrediction: { rate: 100, trend: 25 },
        },
        gemini: { ...emptyPool, name: "Gemini" },
        claude: { ...emptyPool, name: "Claude" },
      },
    })
  );
  assert.ok(svg.includes("<svg"), "single-point credits with forecast must not show NO DATA");
  const forecast = svg.match(/<path d="([^"]+)"[^>]*data-forecast="window"/)?.[1];
  const trend = svg.match(/<path d="([^"]+)"[^>]*stroke-dasharray="7 4"/)?.[1];
  assert.ok(forecast && trend);
  const points = path => path.split(" ").map(cmd => cmd.slice(1).split(",").map(Number));
  const solid = points(forecast), dashed = points(trend);
  assert.equal(solid.length, 2, "no trailing zero segment");
  assert.equal(dashed.length, 2);
  assert.deepEqual(solid[0], dashed[0]);
  assert.equal(solid[1][1], dashed[1][1]);
  assert.ok(Math.abs((solid[1][0] - solid[0][0]) * 4 - (dashed[1][0] - dashed[0][0])) < 0.5);

});

test("Flyout labels account-wide credit rate as CREDITS and Dashboard avoids infinity at 0cr", async (t) => {
  const server = await createServer({
    root: fileURLToPath(new URL("../", import.meta.url)),
    configFile: false,
    server: { middlewareMode: true, hmr: false, ws: false, watch: null },
    optimizeDeps: { noDiscovery: true },
  });
  t.after(() => server.close());
  const { FlyoutPanel } = await server.ssrLoadModule("/src/components/FlyoutPanel.tsx");
  const { DashboardWindow } = await server.ssrLoadModule("/src/components/DashboardWindow.tsx");

  const snap = {
    source: "live_mem",
    fetchedAtMs: 1_000_000,
    accounts: [
      {
        id: "openai",
        name: "OpenAI Pro",
        activeCount: 0,
        calls1h: 5,
        calls6h: 5,
        credits: 0,
        pools: [
          {
            id: "codex-gpt",
            label: "GPT (Codex)",
            shortTag: "GPT",
            bgBase: "#1E304F",
            bgFill: "#254D8A",
            edgeColor: "#60A5FA",
            accent: "#3B82F6",
            remPct: 0,
            credits: 0,
            creditsMode: true,
            creditsRateLive: 1222.4,
            creditsRateSustained: 1222.4,
            creditsRate1h: 20.0,
            creditsRate6h: 3.3,
            creditsEtaHours: null,
            creditsPaceRatio: null,
            inFlight: false,
            peerInFlight: true,
            hoursUntilReset: 10,
            sparkline: [],
          },
        ],
      },
    ],
    activeFlights: [],
    peers: [],
  };
  const cfg = {
    mode: "detailed",
    placement: "right",
    refreshSec: 1,
    material: "solid",
    peerSyncMode: "low_bw",
    lang: "en",
    openaiName: "OpenAI Pro",
    googleName: "Google Ultra",
  };
  const flyoutHtml = renderToStaticMarkup(
    createElement(FlyoutPanel, {
      snapshot: snap,
      config: cfg,
      onRefresh: async () => {},
      onOpenDashboard: () => {},
      onUpdateConfig: () => {},
      onHide: () => {},
    })
  );
  assert.ok(flyoutHtml.includes("CREDITS"), "flyout must not mislabel account-wide credits burn as LOCAL");
  assert.ok(!flyoutHtml.includes("LOCAL -1222"), "flyout must not attribute credits rate to LOCAL");

  const dashHtml = renderToStaticMarkup(
    createElement(DashboardWindow, {
      snapshot: snap,
      config: cfg,
      onRefresh: async () => {},
      onUpdateConfig: () => {},
    })
  );
  assert.ok(dashHtml.includes("EXHAUSTED"), "dashboard must show EXHAUSTED instead of ∞ at 0cr");
  assert.ok(!dashHtml.includes(">∞<"), "dashboard must not show ∞ when credits are 0");

  // P1-10: idle exit from creditsMode with both remPct=0 and credits=0 still shows EXHAUSTED, not ∞
  const idleZeroSnap = {
    ...snap,
    accounts: [{
      ...snap.accounts[0],
      pools: [{
        ...snap.accounts[0].pools[0],
        creditsMode: false,
        creditsRateLive: 0,
        creditsRateSustained: null,
        creditsRate1h: 0,
        creditsRate6h: 0,
        rateLive: 0,
        rate1h: 0,
        rate6h: 0,
        peerInFlight: false,
      }],
    }],
  };
  const idleZeroHtml = renderToStaticMarkup(
    createElement(DashboardWindow, {
      snapshot: idleZeroSnap,
      config: cfg,
      onRefresh: async () => {},
      onUpdateConfig: () => {},
    })
  );
  assert.ok(idleZeroHtml.includes("EXHAUSTED"));
  assert.ok(!idleZeroHtml.includes(">∞<"));

  // P1-9 & P2-3: 1.32cr, sustained 0.14cr/h, pace 1.27x -> Trim -21% (never Margin +10%!), 0.4cr/h preserved
  const paceSnap = {
    ...snap,
    accounts: [{
      ...snap.accounts[0],
      credits: 1.32,
      pools: [{
        ...snap.accounts[0].pools[0],
        credits: 1.32,
        creditsMode: true,
        creditsRateLive: 0.4,
        creditsRateSustained: 0.14,
        creditsRate1h: 0.4,
        creditsRate6h: 0.4,
        creditsEtaHours: 1.32 / 0.14,
        creditsPaceRatio: 0.14 / (1.32 / 12),
        hoursUntilReset: 12,
      }],
    }],
  };
  const paceHtml = renderToStaticMarkup(
    createElement(DashboardWindow, {
      snapshot: paceSnap,
      config: cfg,
      onRefresh: async () => {},
      onUpdateConfig: () => {},
    })
  );
  assert.ok(paceHtml.includes("Trim -21%"), "advice must agree with backend pace 1.27x");
  assert.ok(!paceHtml.includes("Margin"), "must never advise increasing concurrency when pace > 1");
  assert.ok(paceHtml.includes("0.4cr/h"), "small 0.4cr/h summary rate must not round to 0cr/h");
});

test("Round-2 chart boundary, offline gap, stale-history live balance, and live 0cr coverage", async (t) => {
  const server = await createServer({
    root: fileURLToPath(new URL("../", import.meta.url)),
    configFile: false,
    server: { middlewareMode: true, hmr: false, ws: false, watch: null },
    optimizeDeps: { noDiscovery: true },
  });
  t.after(() => server.close());
  const { QuotaChart } = await server.ssrLoadModule("/src/components/QuotaChart.tsx");
  const { TaskbarStrip } = await server.ssrLoadModule("/src/components/TaskbarStrip.tsx");
  const emptyPool = { remPct: null, ratePctPerH: 0, resetUnix: null };

  // P1-11a: range [100, 400] with nowUnix=450 stays on % axis despite live creditsMode=true
  const pastSvg = renderToStaticMarkup(
    createElement(QuotaChart, {
      series: [
        { t: 100, kind: "server_step", codexSmoothPct: 85, codexCredits: 500 },
        { t: 300, kind: "server_step", codexSmoothPct: 80, codexCredits: 500 },
      ],
      viewMode: "buckets",
      axisMode: "unified",
      density: "std",
      autoZoom: false,
      show5h: false,
      rangeFrom: 100,
      rangeTo: 400,
      nowUnix: 450,
      lang: "en",
      pools: {
        codex: { name: "Codex", remPct: 0, ratePctPerH: 0, resetUnix: 10000, credits: 500, creditsMode: true },
        gemini: { ...emptyPool, name: "Gemini" },
        claude: { ...emptyPool, name: "Claude" },
      },
    })
  );
  assert.ok(!pastSvg.includes("Credits · cr"), "past % window must not switch to credits via 60s slack");

  // P1-11b: window starting exactly on exhaustion tick (after 1% -> 0% step) DOES switch to credits
  const exactExhaustSvg = renderToStaticMarkup(
    createElement(QuotaChart, {
      series: [
        { t: 900, kind: "server_step", codexSmoothPct: 1, codexCredits: 500 },
        { t: 1000, kind: "server_step", codexSmoothPct: 0, codexCredits: 500 },
        { t: 1200, kind: "server_step", codexSmoothPct: 0, codexCredits: 495 },
      ],
      viewMode: "buckets",
      axisMode: "unified",
      density: "std",
      autoZoom: false,
      show5h: false,
      rangeFrom: 1000,
      rangeTo: 1500,
      nowUnix: 5000,
      lang: "en",
      pools: {
        codex: { name: "Codex", remPct: 99, ratePctPerH: 0, resetUnix: 90000, credits: 495, creditsMode: false },
        gemini: { ...emptyPool, name: "Gemini" },
        claude: { ...emptyPool, name: "Claude" },
      },
    })
  );
  assert.ok(exactExhaustSvg.includes("Credits · cr"), "exact exhaustion start tick must switch to credits");

  // P1-11c: explicit creditsMode=false on live window stays on % even if cached history ends at 0%
  const postResetSvg = renderToStaticMarkup(
    createElement(QuotaChart, {
      series: [
        { t: 1000, kind: "server_step", codexSmoothPct: 0, codexCredits: 500 },
        { t: 1200, kind: "server_step", codexSmoothPct: 0, codexCredits: 495 },
      ],
      viewMode: "buckets",
      axisMode: "unified",
      density: "std",
      autoZoom: false,
      show5h: false,
      rangeFrom: 1000,
      rangeTo: 1500,
      nowUnix: 1300,
      lang: "en",
      pools: {
        codex: { name: "Codex", remPct: 100, ratePctPerH: 0, resetUnix: 90000, credits: 495, creditsMode: false },
        gemini: { ...emptyPool, name: "Gemini" },
        claude: { ...emptyPool, name: "Claude" },
      },
    })
  );
  assert.ok(!postResetSvg.includes("Credits · cr"), "explicit creditsMode=false on live window must stay on %");

  // P1-12a: 10,000s offline gap before viewport must NOT synthesize a connected line from fromU
  const gapSvg = renderToStaticMarkup(
    createElement(QuotaChart, {
      series: [
        { t: 10, kind: "server_step", codexSmoothPct: 0, codexCredits: 500 },
        { t: 10010, kind: "server_step", codexSmoothPct: 0, codexCredits: 480 },
      ],
      viewMode: "buckets",
      axisMode: "unified",
      density: "std",
      autoZoom: false,
      show5h: false,
      rangeFrom: 10000,
      rangeTo: 10100,
      nowUnix: 10010,
      lang: "en",
      pools: {
        codex: { name: "Codex", remPct: 0, ratePctPerH: 0, resetUnix: 90000, credits: 480, creditsMode: true },
        gemini: { ...emptyPool, name: "Gemini" },
        claude: { ...emptyPool, name: "Claude" },
      },
    })
  );
  assert.ok(!gapSvg.includes('stroke="#F59E0B" stroke-width="2.2"'), "must not connect across 10,000s offline gap");
  assert.ok(gapSvg.includes("<circle"), "isolated live credit point must render as a marker dot");

  // P1-12b & P1-12c: stale 7h history + live 500cr must NOT clip Y-axis at 116cr; live 0cr must render SVG
  const staleLiveSvg = renderToStaticMarkup(
    createElement(QuotaChart, {
      series: [{ t: 1000, kind: "server_step", codexSmoothPct: 0, codexCredits: 100 }],
      viewMode: "buckets",
      axisMode: "unified",
      density: "std",
      autoZoom: false,
      show5h: false,
      rangeFrom: 1000,
      rangeTo: 30000,
      nowUnix: 26200,
      lang: "en",
      pools: {
        codex: {
          name: "Codex",
          remPct: 0,
          ratePctPerH: 0,
          resetUnix: 90000,
          credits: 500,
          creditsMode: true,
          creditsRatePerH: 250,
        },
        gemini: { ...emptyPool, name: "Gemini" },
        claude: { ...emptyPool, name: "Claude" },
      },
    })
  );
  assert.ok(staleLiveSvg.includes("580cr") || staleLiveSvg.includes("564cr") || /5[6-9]\dcr/.test(staleLiveSvg), "axis max must include live 500cr");

  const zeroLiveSvg = renderToStaticMarkup(
    createElement(QuotaChart, {
      series: [],
      viewMode: "buckets",
      axisMode: "unified",
      density: "std",
      autoZoom: false,
      show5h: false,
      rangeFrom: 1000,
      rangeTo: 2000,
      nowUnix: 1500,
      lang: "en",
      pools: {
        codex: { name: "Codex", remPct: 0, ratePctPerH: 0, resetUnix: 90000, credits: 0, creditsMode: true, creditsRatePerH: 100 },
        gemini: { ...emptyPool, name: "Gemini" },
        claude: { ...emptyPool, name: "Claude" },
      },
    })
  );
  assert.ok(zeroLiveSvg.includes("<svg"), "live 0cr in creditsMode must render chart instead of NO DATA");

  // P1-13 & P2-1: mini, icon (distinct bar width for 0.01cr vs 5332cr), and peerInFlight pending dots
  const makeBarSnap = (credits, overrides = {}) => ({
    source: "live_mem",
    fetchedAtMs: 1_000_000,
    accounts: [{
      id: "openai",
      name: "OpenAI Pro",
      activeCount: 0,
      calls1h: 0,
      calls6h: 0,
      credits,
      pools: [{
        id: "codex-gpt",
        label: "GPT (Codex)",
        shortTag: "GPT",
        bgBase: "#1E304F",
        bgFill: "#254D8A",
        edgeColor: "#60A5FA",
        accent: "#3B82F6",
        remPct: 0,
        credits,
        creditsMode: true,
        creditsRateLive: 0,
        inFlight: false,
        peerInFlight: true,
        hoursUntilReset: 10,
        sparkline: [],
        ...overrides,
      }],
    }],
    activeFlights: [],
  });
  const baseCfg = {
    placement: "right",
    refreshSec: 1,
    material: "solid",
    peerSyncMode: "low_bw",
    lang: "zh",
    openaiName: "OpenAI Pro",
    googleName: "Google Ultra",
  };
  const miniHtml = renderToStaticMarkup(
    createElement(TaskbarStrip, { snapshot: makeBarSnap(5331.82), config: { ...baseCfg, mode: "mini" }, flyoutOpen: false, onToggleFlyout: () => {} })
  );
  assert.ok(miniHtml.includes("5332cr"));
  const iconLow = renderToStaticMarkup(
    createElement(TaskbarStrip, { snapshot: makeBarSnap(0.01), config: { ...baseCfg, mode: "icon" }, flyoutOpen: false, onToggleFlyout: () => {} })
  );
  const iconHigh = renderToStaticMarkup(
    createElement(TaskbarStrip, { snapshot: makeBarSnap(5331.82), config: { ...baseCfg, mode: "icon" }, flyoutOpen: false, onToggleFlyout: () => {} })
  );
  assert.notEqual(iconLow, iconHigh, "icon tier bar must visually distinguish 0.01cr from 5332cr");
  const peerPendingDetailed = renderToStaticMarkup(
    createElement(TaskbarStrip, { snapshot: makeBarSnap(5331.82), config: { ...baseCfg, mode: "detailed" }, flyoutOpen: false, onToggleFlyout: () => {} })
  );
  assert.ok(peerPendingDetailed.includes("···"), "peerInFlight with 0 live cr rate must show pending dots");
});

test("Round-3 chart zoomed-gap, 1s live drop, large-balance axis labels, 0.005 threshold, and Flyout header", async (t) => {
  // P2-2: 10500 -> 10499 produces distinguishable axis labels instead of collapsing to 10.5k
  assert.equal(fmtCreditsAxis(10500, 100), "10500cr");
  assert.equal(fmtCreditsAxis(10499, 2), "10499.0cr");
  assert.equal(fmtCreditsAxis(10500, 2000), "10.5k");

  // P2-3: 0.04% remaining stays in percentage axis (aligned with live <= 0.005 threshold)
  assert.equal(
    shouldAutoUseCreditsAxis(
      [{ t: 100, v: 0.04 }, { t: 200, v: 0.04 }],
      [{ t: 100, v: 500 }, { t: 200, v: 495 }],
      false,
      495,
      false
    ),
    false
  );

  const server = await createServer({
    root: fileURLToPath(new URL("../", import.meta.url)),
    configFile: false,
    server: { middlewareMode: true, hmr: false, ws: false, watch: null },
    optimizeDeps: { noDiscovery: true },
  });
  t.after(() => server.close());
  const { QuotaChart } = await server.ssrLoadModule("/src/components/QuotaChart.tsx");
  const { FlyoutPanel } = await server.ssrLoadModule("/src/components/FlyoutPanel.tsx");
  const emptyPool = { remPct: null, ratePctPerH: 0, resetUnix: null };

  // P1-7: zooming into [5000, 9500] across an 8000s offline gap (t=1000..9000) must NOT connect
  for (const viewMode of ["buckets", "overlay"]) {
    const svg = renderToStaticMarkup(
      createElement(QuotaChart, {
        series: [
          { t: 1000, kind: "server_step", codexSmoothPct: 0, codexCredits: 500 },
          { t: 9000, kind: "server_step", codexSmoothPct: 0, codexCredits: 480 },
        ],
        viewMode,
        axisMode: "unified",
        density: "std",
        autoZoom: false,
        show5h: false,
        rangeFrom: 5000,
        rangeTo: 9500,
        nowUnix: 9000,
        lang: "en",
        pools: {
          codex: { name: "Codex", remPct: 0, ratePctPerH: 0, resetUnix: 90000, credits: 480, creditsMode: true },
          gemini: { ...emptyPool, name: "Gemini" },
          claude: { ...emptyPool, name: "Claude" },
        },
      })
    );
    assert.ok(!svg.includes('stroke="#F59E0B" stroke-width="2.2"'), `${viewMode} must not fabricate line across zoomed 8000s gap`);
  }

  // P2-1: 1s later live balance change (500 -> 0) is NOT suppressed by 2s debounce
  const fastDropSvg = renderToStaticMarkup(
    createElement(QuotaChart, {
      series: [{ t: 1999, kind: "server_step", codexSmoothPct: 0, codexCredits: 500 }],
      viewMode: "buckets",
      axisMode: "unified",
      density: "std",
      autoZoom: false,
      show5h: false,
      rangeFrom: 1900,
      rangeTo: 3000,
      nowUnix: 2000,
      lang: "en",
      pools: {
        codex: { name: "Codex", remPct: 0, ratePctPerH: 0, resetUnix: 90000, credits: 0, creditsMode: true, creditsRatePerH: 100 },
        gemini: { ...emptyPool, name: "Gemini" },
        claude: { ...emptyPool, name: "Claude" },
      },
    })
  );
  assert.ok(fastDropSvg.includes('stroke="#F59E0B" stroke-width="2.2"'), "1s balance change 500->0 must connect to live 0cr point");

  // P2-5: Flyout header formats 0.04cr consistently as 0.04cr (never Cr 0)
  const flyHtml = renderToStaticMarkup(
    createElement(FlyoutPanel, {
      snapshot: {
        source: "live_mem",
        fetchedAtMs: 1_000_000,
        accounts: [{
          id: "openai",
          name: "OpenAI Pro",
          activeCount: 0,
          calls1h: 0,
          calls6h: 0,
          credits: 0.04,
          pools: [{
            id: "codex-gpt",
            label: "GPT (Codex)",
            shortTag: "GPT",
            bgBase: "#1E304F",
            bgFill: "#254D8A",
            edgeColor: "#60A5FA",
            accent: "#3B82F6",
            remPct: 0,
            credits: 0.04,
            creditsMode: true,
            creditsRateLive: 0,
            hoursUntilReset: 10,
            sparkline: [],
          }],
        }],
        activeFlights: [],
        peers: [],
      },
      config: {
        mode: "detailed",
        placement: "right",
        refreshSec: 1,
        material: "solid",
        peerSyncMode: "low_bw",
        lang: "en",
        openaiName: "OpenAI Pro",
        googleName: "Google Ultra",
      },
      onRefresh: async () => {},
      onOpenDashboard: () => {},
      onUpdateConfig: () => {},
      onHide: () => {},
    })
  );
  assert.ok(!flyHtml.includes("Cr 0"), "Flyout account header must not round 0.04cr down to Cr 0");
  assert.ok(flyHtml.includes("0.04cr"));
});

test("TaskbarStrip replaces 0.00% with 5332cr and shows -cr speed across visual tiers", async (t) => {
  const server = await createServer({
    root: fileURLToPath(new URL("../", import.meta.url)),
    configFile: false,
    server: { middlewareMode: true, hmr: false, ws: false, watch: null },
    optimizeDeps: { noDiscovery: true },
  });
  t.after(() => server.close());
  const { TaskbarStrip } = await server.ssrLoadModule("/src/components/TaskbarStrip.tsx");

  const makeSnapshot = (overrides = {}) => ({
    source: "live_mem",
    fetchedAtMs: 1_000_000,
    accounts: [
      {
        id: "openai",
        name: "OpenAI Pro",
        activeCount: 2,
        calls1h: 40,
        calls6h: 120,
        credits: 5331.82,
        pools: [
          {
            id: "codex-gpt",
            label: "GPT (Codex)",
            shortTag: "GPT",
            bgBase: "#1E304F",
            bgFill: "#254D8A",
            edgeColor: "#60A5FA",
            accent: "#3B82F6",
            remPct: 0.0,
            credits: 5331.82,
            creditsMode: true,
            creditsRateLive: 842.4,
            creditsRate1h: 620.0,
            creditsRate6h: 410.0,
            creditsEtaHours: 6.3,
            creditsPaceRatio: 1.4,
            rateLive: 12.5,
            rateRemote: 99.9,
            inFlight: true,
            activeCount: 2,
            activeModels: [{ model: "gpt-6.3-astra", shortName: "63A", count: 2 }],
            hoursUntilReset: 120,
            sparkline: [],
            ...overrides,
          },
        ],
      },
    ],
    activeFlights: [],
  });

  const cfgBase = {
    placement: "right",
    refreshSec: 1,
    material: "solid",
    peerSyncMode: "low_bw",
    lang: "zh",
    openaiName: "OpenAI Pro",
    googleName: "Google Ultra",
  };

  // Detailed 3-row mode
  const detailedHtml = renderToStaticMarkup(
    createElement(TaskbarStrip, {
      snapshot: makeSnapshot(),
      config: { ...cfgBase, mode: "detailed" },
      flyoutOpen: false,
      onToggleFlyout: () => {},
    })
  );
  assert.ok(detailedHtml.includes("5332cr"), "detailed must show 5332cr");
  assert.ok(detailedHtml.includes("-842cr/h"), "detailed must show -cr/h speed");
  assert.ok(!detailedHtml.includes("0.00%"), "detailed must replace 0.00%");
  assert.ok(!detailedHtml.includes("-12.5"), "detailed must not show % burn speed");

  // Compact 2-row mode
  const compactHtml = renderToStaticMarkup(
    createElement(TaskbarStrip, {
      snapshot: makeSnapshot(),
      config: { ...cfgBase, mode: "compact" },
      flyoutOpen: false,
      onToggleFlyout: () => {},
    })
  );
  assert.ok(compactHtml.includes("5332cr"));
  assert.ok(compactHtml.includes("-842cr"));
  assert.ok(!compactHtml.includes("0.00%"));

  // Stacked mode (wide enough for rate column)
  const prevWindow = globalThis.window;
  globalThis.window = { innerWidth: 210, addEventListener() {}, removeEventListener() {} };
  try {
    const stackedHtml = renderToStaticMarkup(
      createElement(TaskbarStrip, {
        snapshot: makeSnapshot(),
        config: { ...cfgBase, mode: "stacked" },
        flyoutOpen: false,
        onToggleFlyout: () => {},
      })
    );
    assert.ok(stackedHtml.includes("5332cr"));
    assert.ok(stackedHtml.includes("-842cr"));
    assert.ok(!stackedHtml.includes("0.0%"));
  } finally {
    if (prevWindow === undefined) delete globalThis.window;
    else globalThis.window = prevWindow;
  }

  // Pending first credit deduction while in-flight shows pulsing dots, not percentage rate
  const pendingHtml = renderToStaticMarkup(
    createElement(TaskbarStrip, {
      snapshot: makeSnapshot({ creditsRateLive: 0 }),
      config: { ...cfgBase, mode: "detailed" },
      flyoutOpen: false,
      onToggleFlyout: () => {},
    })
  );
  assert.ok(pendingHtml.includes("5332cr"));
  assert.ok(pendingHtml.includes("···"));
  assert.ok(!pendingHtml.includes("-12.5"));
});

test("QuotaChart auto-switches Codex lane to credits axis in live and historical exhausted windows", async (t) => {
  const series = [
    { t: 1000, kind: "server_step", codexSmoothPct: 0, codexServerPct: 0, codexCredits: 5331.8 },
    { t: 1600, kind: "server_step", codexSmoothPct: 0, codexServerPct: 0, codexCredits: 5290.2 },
    { t: 2200, kind: "server_step", codexSmoothPct: 0, codexServerPct: 0, codexCredits: 5256.0 },
  ];
  const crPts = buildCodexCreditsSeries(series);
  assert.equal(crPts.length, 3);
  assert.equal(isCreditsSeriesBreak(600, -41.6), false);
  assert.equal(isCreditsSeriesBreak(600, 500), true);
  assert.equal(
    shouldAutoUseCreditsAxis(
      series.map((s) => ({ t: s.t, v: s.codexSmoothPct })),
      crPts,
      false,
      5256,
      false
    ),
    true
  );

  const server = await createServer({
    root: fileURLToPath(new URL("../", import.meta.url)),
    configFile: false,
    server: { middlewareMode: true, hmr: false, ws: false, watch: null },
    optimizeDeps: { noDiscovery: true },
  });
  t.after(() => server.close());
  const { QuotaChart } = await server.ssrLoadModule("/src/components/QuotaChart.tsx");

  const emptyPool = { remPct: null, ratePctPerH: 0, resetUnix: null };
  for (const viewMode of ["buckets", "overlay"]) {
    const svg = renderToStaticMarkup(
      createElement(QuotaChart, {
        series,
        viewMode,
        axisMode: "unified",
        density: "std",
        autoZoom: false,
        show5h: false,
        rangeFrom: 1000,
        rangeTo: 3000,
        nowUnix: 2200,
        lang: "zh",
        pools: {
          codex: {
            name: "OpenAI Pro",
            remPct: 0,
            serverRemInt: 0,
            ratePctPerH: 0,
            resetUnix: 80000,
            credits: 5256.0,
            creditsMode: true,
            creditsRatePerH: 220,
          },
          gemini: { ...emptyPool, name: "Gemini" },
          claude: { ...emptyPool, name: "Claude" },
        },
      })
    );
    assert.ok(svg.includes("#F59E0B"), `${viewMode} should draw amber credits stroke`);
    assert.ok(svg.includes("cr</text>"), `${viewMode} should render cr Y-axis labels`);
    if (viewMode === "buckets") {
      assert.ok(svg.includes("余额轴 · cr"), "buckets lane header should mark credits axis");
    }
  }
});

test("Round-4 frontend fixes: 6-digit narrow axis, 1s sub-0.05cr live tick, and zoomed offline gap tooltip", async (t) => {
  // P2-2: 6-digit narrow span (105000 -> 104999) stays distinguishable instead of collapsing to 105.0k
  assert.equal(fmtCreditsAxis(105000, 100), "105000cr");
  assert.equal(fmtCreditsAxis(104999, 100), "104999cr");
  assert.equal(fmtCreditsAxis(105000, 2), "105000.0cr");
  assert.equal(fmtCreditsAxis(105000, 2000), "105.0k");

  const server = await createServer({
    root: fileURLToPath(new URL("../", import.meta.url)),
    configFile: false,
    server: { middlewareMode: true, hmr: false, ws: false, watch: null },
    optimizeDeps: { noDiscovery: true },
  });
  t.after(() => server.close());
  const { sliceCreditsForWindow, valueAtTime } = await server.ssrLoadModule(
    "/src/components/QuotaChart.tsx"
  );

  // P2-1: 1s live drop from 0.03cr -> 0.02cr is not suppressed by 0.05 tolerance
  const pts = sliceCreditsForWindow(
    [{ t: 1999, v: 0.03 }],
    1900,
    2100,
    2000,
    0.02
  );
  assert.deepEqual(pts, [
    { t: 1999, v: 0.03 },
    { t: 2000, v: 0.02 },
  ]);

  // P2-4: hovering inside a zoomed offline gap [5000, 9500] returns null instead of fabricating endpoint value
  const zoomedGapPts = sliceCreditsForWindow(
    [
      { t: 1000, v: 500 },
      { t: 9000, v: 480 },
    ],
    5000,
    9500,
    9000,
    480
  );
  assert.deepEqual(zoomedGapPts, [{ t: 9000, v: 480 }]);
  assert.equal(valueAtTime(zoomedGapPts, 5500, isCreditsSeriesBreak), null);
  assert.equal(valueAtTime(zoomedGapPts, 8950, isCreditsSeriesBreak), 480);
});

test("Round-5 frontend fixes: flat/boundary historical credits axis, live rollover endpoint, and immutability", async (t) => {
  const server = await createServer({
    root: fileURLToPath(new URL("../", import.meta.url)),
    configFile: false,
    server: { middlewareMode: true, hmr: false, ws: false, watch: null },
    optimizeDeps: { noDiscovery: true },
  });
  t.after(() => server.close());
  const { QuotaChart, sliceForWindow, sliceCreditsForWindow, valueAtTime } = await server.ssrLoadModule(
    "/src/components/QuotaChart.tsx"
  );
  const { fmtCreditsNumber } = await server.ssrLoadModule("/src/creditsFormat.ts");
  const emptyPool = { remPct: null, ratePctPerH: 0, resetUnix: null };

  // P1-12a: flat exhausted historical window [1000, 1500] with positive credits switches to cr axis
  for (const viewMode of ["buckets", "overlay"]) {
    const svg = renderToStaticMarkup(
      createElement(QuotaChart, {
        series: [
          { t: 1000, kind: "server_step", codexSmoothPct: 0, codexCredits: 500 },
          { t: 1200, kind: "server_step", codexSmoothPct: 0, codexCredits: 500 },
        ],
        viewMode,
        axisMode: "unified",
        density: "std",
        autoZoom: false,
        show5h: false,
        rangeFrom: 1000,
        rangeTo: 1500,
        nowUnix: 5000,
        lang: "en",
        pools: {
          codex: { name: "Codex", remPct: 99, ratePctPerH: 0, resetUnix: 90000, credits: 500, creditsMode: false },
          gemini: { ...emptyPool, name: "Gemini" },
          claude: { ...emptyPool, name: "Claude" },
        },
      })
    );
    assert.ok(svg.includes("cr</text>"), `${viewMode} must switch flat exhausted historical balance to cr axis`);
  }

  // P1-12b: opening point just outside viewport (t=990) still switches [1000, 1500] to cr axis
  for (const viewMode of ["buckets", "overlay"]) {
    const svg = renderToStaticMarkup(
      createElement(QuotaChart, {
        series: [
          { t: 990, kind: "server_step", codexSmoothPct: 0, codexCredits: 500 },
          { t: 1200, kind: "server_step", codexSmoothPct: 0, codexCredits: 490 },
        ],
        viewMode,
        axisMode: "unified",
        density: "std",
        autoZoom: false,
        show5h: false,
        rangeFrom: 1000,
        rangeTo: 1500,
        nowUnix: 5000,
        lang: "en",
        pools: {
          codex: { name: "Codex", remPct: 99, ratePctPerH: 0, resetUnix: 90000, credits: 490, creditsMode: false },
          gemini: { ...emptyPool, name: "Gemini" },
          claude: { ...emptyPool, name: "Claude" },
        },
      })
    );
    assert.ok(svg.includes("cr</text>"), `${viewMode} must switch zoom-boundary historical credits drop to cr axis`);
  }

  // P1-12c: exhausted 0% with 0cr (no paid balance) stays on % axis
  assert.equal(
    shouldAutoUseCreditsAxis(
      [{ t: 1000, v: 0 }, { t: 1200, v: 0 }],
      [{ t: 1000, v: 0 }, { t: 1200, v: 0 }],
      false,
      0,
      false
    ),
    false
  );

  // P1-13: confirmed live rollover (0% -> 99% at t=1300) must NOT clamp solid trajectory down to 0%
  const rolledPts = sliceForWindow(
    [
      { t: 1000, v: 0 },
      { t: 1200, v: 0 },
    ],
    1000,
    1500,
    1300,
    99
  );
  assert.deepEqual(rolledPts, [
    { t: 1000, v: 0 },
    { t: 1200, v: 0 },
    { t: 1300, v: 99 },
  ]);
  for (const viewMode of ["buckets", "overlay"]) {
    const svg = renderToStaticMarkup(
      createElement(QuotaChart, {
        series: [
          { t: 1000, kind: "server_step", codexSmoothPct: 0, codexServerPct: 0, codexCredits: 500 },
          { t: 1200, kind: "server_step", codexSmoothPct: 0, codexServerPct: 0, codexCredits: 490 },
        ],
        viewMode,
        axisMode: "unified",
        density: "std",
        autoZoom: false,
        show5h: false,
        rangeFrom: 1000,
        rangeTo: 1500,
        nowUnix: 1300,
        lang: "en",
        pools: {
          codex: {
            name: "Codex",
            remPct: 99,
            serverRemInt: 99,
            lastAnchorTs: 1300,
            ratePctPerH: 0,
            resetUnix: 90000,
            credits: 490,
            creditsMode: false,
          },
          gemini: { ...emptyPool, name: "Gemini" },
          claude: { ...emptyPool, name: "Claude" },
        },
      })
    );
    assert.ok(!svg.includes("Credits · cr"), `${viewMode} must exit credits axis after rollover`);
    assert.ok(
      /<circle[^>]*r="3"[^>]*fill="#4EA8DE"|<circle[^>]*fill="#4EA8DE"[^>]*r="3"/.test(svg),
      `${viewMode} must render the live post-rollover 99% data dot (not merely a header swatch)`
    );
  }

  // P1-12 (Round-6): 6h+ offline gap live rollover AND near-full rollover (97% -> 100%)
  const longGapRollover = sliceForWindow(
    [
      { t: 1000, v: 0 },
      { t: 1200, v: 0 },
    ],
    1000,
    30000,
    27000,
    99,
    true
  );
  assert.deepEqual(longGapRollover, [
    { t: 1000, v: 0 },
    { t: 1200, v: 0 },
    { t: 27000, v: 99 },
  ]);
  const nearFullRollover = sliceForWindow(
    [{ t: 1000, v: 97 }],
    1000,
    2000,
    1300,
    100,
    true
  );
  assert.deepEqual(nearFullRollover, [
    { t: 1000, v: 97 },
    { t: 1300, v: 100 },
  ]);
  for (const viewMode of ["buckets", "overlay"]) {
    const svg = renderToStaticMarkup(
      createElement(QuotaChart, {
        series: [
          { t: 1000, kind: "server_step", codexSmoothPct: 97, codexServerPct: 97 },
        ],
        viewMode,
        axisMode: "unified",
        density: "std",
        autoZoom: false,
        show5h: false,
        rangeFrom: 1000,
        rangeTo: 2000,
        nowUnix: 1300,
        lang: "en",
        pools: {
          codex: {
            name: "Codex",
            remPct: 100,
            serverRemInt: 100,
            lastAnchorTs: 1300,
            ratePctPerH: 0,
            resetUnix: 90000,
            credits: 500,
            creditsMode: false,
          },
          gemini: { ...emptyPool, name: "Gemini" },
          claude: { ...emptyPool, name: "Claude" },
        },
      })
    );
    assert.ok(
      /<circle[^>]*r="3"[^>]*fill="#4EA8DE"|<circle[^>]*fill="#4EA8DE"[^>]*r="3"/.test(svg),
      `${viewMode} must render isolated 100% live dot after 97%->100% near-full rollover`
    );
  }

  // P2-1 (Round-6/7): viewport [2000, 4000] entirely inside 8000s offline gap [1000..9000] must NOT fabricate any dot in SVG (neither cr nor %)
  const gapOnlySlice = sliceCreditsForWindow(
    [
      { t: 1000, v: 500 },
      { t: 9000, v: 480 },
    ],
    2000,
    4000,
    10000,
    480
  );
  assert.deepEqual(gapOnlySlice, []);
  for (const viewMode of ["buckets", "overlay"]) {
    const svg = renderToStaticMarkup(
      createElement(QuotaChart, {
        series: [
          { t: 1000, kind: "server_step", codexSmoothPct: 0, codexCredits: 500 },
          { t: 9000, kind: "server_step", codexSmoothPct: 0, codexCredits: 480 },
        ],
        viewMode,
        axisMode: "unified",
        density: "std",
        autoZoom: false,
        show5h: false,
        rangeFrom: 2000,
        rangeTo: 4000,
        nowUnix: 10000,
        lang: "en",
        pools: {
          codex: { name: "Codex", remPct: 0, ratePctPerH: 0, resetUnix: 90000, credits: 480, creditsMode: true },
          gemini: { ...emptyPool, name: "Gemini" },
          claude: { ...emptyPool, name: "Claude" },
        },
      })
    );
    assert.ok(
      !/<circle[^>]*r="3"/.test(svg),
      `${viewMode} must NOT render any fabricated data dot inside a gap-only viewport`
    );
  }

  // P2-2 & P2-3 (Round-7): shared adaptive hero precision across all surfaces & exact UBP legacy threshold parity
  const mkLegacy = (remPct) => ({
    id: "codex-gpt",
    label: "GPT (Codex)",
    shortTag: "GPT",
    bgBase: "#1E304F",
    bgFill: "#254D8A",
    edgeColor: "#60A5FA",
    accent: "#3B82F6",
    remPct,
    credits: 100.5,
    sparkline: [],
  });
  assert.equal(isPoolCreditsMode(mkLegacy(0.00504)), true);
  assert.equal(isPoolCreditsMode(mkLegacy(0.005045)), false);
  assert.equal(isPoolCreditsMode(mkLegacy(0.005048)), false);
  assert.equal(isPoolCreditsMode(mkLegacy(0.00505)), false);
  assert.equal(fmtCreditsHero(5331.82), "5332cr");
  assert.equal(fmtCreditsHero(100.5), "101cr");
  assert.equal(fmtCreditsHero(10.25), "10.3cr");
  const { DashboardWindow } = await server.ssrLoadModule("/src/components/DashboardWindow.tsx");
  const dashHeroHtml = renderToStaticMarkup(
    createElement(DashboardWindow, {
      snapshot: {
        source: "live_mem",
        fetchedAtMs: 1_000_000,
        accounts: [{
          id: "openai",
          name: "OpenAI Pro",
          activeCount: 0,
          calls1h: 0,
          calls6h: 0,
          credits: 5331.82,
          pools: [{ ...mkLegacy(0), credits: 5331.82, creditsMode: true, creditsRateLive: 0, hoursUntilReset: 10 }],
        }],
        activeFlights: [],
        peers: [],
      },
      config: {
        mode: "detailed",
        placement: "right",
        refreshSec: 1,
        material: "solid",
        peerSyncMode: "low_bw",
        lang: "en",
        openaiName: "OpenAI Pro",
        googleName: "Google Ultra",
      },
      onRefresh: async () => {},
      onUpdateConfig: () => {},
    })
  );
  assert.ok(dashHeroHtml.includes(">5332<"), "Dashboard hero must share adaptive hero rounding (5332cr)");
  assert.ok(!dashHeroHtml.includes("Y: 0–100%"), "Full-axis toggle must stay unit-agnostic when credits axis is active");
  assert.ok(dashHeroHtml.includes("Y: FULL"));

  // R8-11: zooming into [1200, 1800] inside a continuous 20-min exhausted credits interval [1000..2200] stays on cr axis
  for (const viewMode of ["buckets", "overlay"]) {
    const svg = renderToStaticMarkup(
      createElement(QuotaChart, {
        series: [
          { t: 1000, kind: "server_step", codexSmoothPct: 0, codexCredits: 500 },
          { t: 1500, kind: "debit", codexSmoothPct: 0 },
          { t: 2200, kind: "server_step", codexSmoothPct: 0, codexCredits: 480 },
        ],
        viewMode,
        axisMode: "unified",
        density: "std",
        autoZoom: false,
        show5h: false,
        rangeFrom: 1200,
        rangeTo: 1800,
        nowUnix: 10000,
        lang: "en",
        pools: {
          codex: { name: "Codex", remPct: 99, ratePctPerH: 0, resetUnix: 90000, credits: 480, creditsMode: false },
          gemini: { ...emptyPool, name: "Gemini" },
          claude: { ...emptyPool, name: "Claude" },
        },
      })
    );
    assert.ok(svg.includes("cr</text>"), `${viewMode} must keep credits axis inside continuous exhausted interval [1200..1800]`);
    assert.ok(!/<circle[^>]*r="3"/.test(svg), `${viewMode} continuous bridge must draw a line, not isolated dots`);
  }

  // R8-P2-01: live top-up break (450cr@9000 -> live 550cr@10000 on [9500, 10000]) must NOT fabricate a synthetic dot at 9500
  const topUpSlice = sliceCreditsForWindow([{ t: 9000, v: 450 }], 9500, 10000, 10000, 550);
  assert.deepEqual(topUpSlice, [{ t: 10000, v: 550 }]);
  for (const viewMode of ["buckets", "overlay"]) {
    const svg = renderToStaticMarkup(
      createElement(QuotaChart, {
        series: [{ t: 9000, kind: "server_step", codexSmoothPct: 0, codexCredits: 450 }],
        viewMode,
        axisMode: "unified",
        density: "std",
        autoZoom: false,
        show5h: false,
        rangeFrom: 9500,
        rangeTo: 10000,
        nowUnix: 10000,
        lang: "en",
        pools: {
          codex: { name: "Codex", remPct: 0, ratePctPerH: 0, resetUnix: 90000, credits: 550, creditsMode: true },
          gemini: { ...emptyPool, name: "Gemini" },
          claude: { ...emptyPool, name: "Claude" },
        },
      })
    );
    const dataDots = svg.match(/<circle[^>]*r="3"/g) ?? [];
    assert.equal(dataDots.length, 1, `${viewMode} must draw only the live 550cr dot, never a synthetic 9500 dot`);
  }

  // R9-07: continuous historical segment [1000->500, 2200->480] clips accurately on BOTH viewport boundaries
  const r9Pts = [
    { t: 1000, v: 500 },
    { t: 2200, v: 480 },
  ];
  const leftInc = sliceCreditsForWindow(r9Pts, 1000, 1800, 10000, 480);
  assert.equal(leftInc.length, 2);
  assert.equal(leftInc[0].t, 1000);
  assert.equal(leftInc[0].v, 500);
  assert.equal(leftInc[1].t, 1800);
  assert.ok(Math.abs(leftInc[1].v - (500 - (20 * 800) / 1200)) < 1e-6);

  const rightInc = sliceCreditsForWindow(r9Pts, 1200, 2200, 10000, 480);
  assert.equal(rightInc.length, 2);
  assert.equal(rightInc[0].t, 1200);
  assert.ok(Math.abs(rightInc[0].v - (500 - (20 * 200) / 1200)) < 1e-6);
  assert.equal(rightInc[1].t, 2200);
  assert.equal(rightInc[1].v, 480);

  for (const [rFrom, rTo] of [[1000, 1800], [1200, 2200]]) {
    for (const viewMode of ["buckets", "overlay"]) {
      const svg = renderToStaticMarkup(
        createElement(QuotaChart, {
          series: [
            { t: 1000, kind: "server_step", codexSmoothPct: 0, codexCredits: 500 },
            { t: 2200, kind: "server_step", codexSmoothPct: 0, codexCredits: 480 },
          ],
          viewMode,
          axisMode: "unified",
          density: "std",
          autoZoom: false,
          show5h: false,
          rangeFrom: rFrom,
          rangeTo: rTo,
          nowUnix: 10000,
          lang: "en",
          pools: {
            codex: { name: "Codex", remPct: 99, ratePctPerH: 0, resetUnix: 90000, credits: 480, creditsMode: false },
            gemini: { ...emptyPool, name: "Gemini" },
            claude: { ...emptyPool, name: "Claude" },
          },
        })
      );
      assert.ok(svg.includes('stroke="#F59E0B" stroke-width="2.2"'), `${viewMode} [${rFrom},${rTo}] must render continuous amber line`);
      assert.ok(!/<circle[^>]*r="3"/.test(svg), `${viewMode} [${rFrom},${rTo}] must not degrade to an isolated dot`);
    }
  }

  // R9-P2-01: same-timestamp live top-up replacement (cached [9000:450, 10000:450] + live 10000:550) draws ONLY the live 550cr dot
  const sameTsTopUp = sliceCreditsForWindow(
    [
      { t: 9000, v: 450 },
      { t: 10000, v: 450 },
    ],
    9500,
    10000,
    10000,
    550
  );
  assert.deepEqual(sameTsTopUp, [{ t: 10000, v: 550 }]);
  for (const viewMode of ["buckets", "overlay"]) {
    const svg = renderToStaticMarkup(
      createElement(QuotaChart, {
        series: [
          { t: 9000, kind: "server_step", codexSmoothPct: 0, codexCredits: 450 },
          { t: 10000, kind: "server_step", codexSmoothPct: 0, codexCredits: 450 },
        ],
        viewMode,
        axisMode: "unified",
        density: "std",
        autoZoom: false,
        show5h: false,
        rangeFrom: 9500,
        rangeTo: 10000,
        nowUnix: 10000,
        lang: "en",
        pools: {
          codex: { name: "Codex", remPct: 0, ratePctPerH: 0, resetUnix: 90000, credits: 550, creditsMode: true },
          gemini: { ...emptyPool, name: "Gemini" },
          claude: { ...emptyPool, name: "Claude" },
        },
      })
    );
    const dataDots = svg.match(/<circle[^>]*r="3"/g) ?? [];
    assert.equal(dataDots.length, 1, `${viewMode} same-ts live top-up must draw only the live 550cr dot`);
  }

  // R10-06: zooming slightly before `now` ([9500, 9900]) must NOT resurrect superseded cached [10000:450] after live 10000:550
  const preNowTopUp = sliceCreditsForWindow(
    [
      { t: 9000, v: 450 },
      { t: 10000, v: 450 },
    ],
    9500,
    9900,
    10000,
    550
  );
  assert.deepEqual(preNowTopUp, []);

  // R13-07: live credits point at viewport left edge (cached 999s, live 1000s, viewport [1000, 1600]) must NOT be suppressed into NO DATA
  const leftEdgeLive = sliceCreditsForWindow([{ t: 999, v: 500 }], 1000, 1600, 1000, 500);
  assert.deepEqual(leftEdgeLive, [{ t: 1000, v: 500 }]);
  for (const viewMode of ["buckets", "overlay"]) {
    const svg = renderToStaticMarkup(
      createElement(QuotaChart, {
        series: [{ t: 999, kind: "server_step", codexSmoothPct: 0, codexCredits: 500 }],
        viewMode,
        axisMode: "unified",
        density: "std",
        autoZoom: false,
        show5h: false,
        rangeFrom: 1000,
        rangeTo: 1600,
        nowUnix: 1000,
        lang: "en",
        pools: {
          codex: { name: "Codex", remPct: 0, ratePctPerH: 0, resetUnix: 90000, credits: 500, creditsMode: true, creditsRatePerH: 0 },
          gemini: { ...emptyPool, name: "Gemini" },
          claude: { ...emptyPool, name: "Claude" },
        },
      })
    );
    assert.ok(svg.includes("<svg") && svg.includes("cr</text>"), `${viewMode} must render live 500cr dot at left edge instead of NO DATA`);
  }

  // R14-09: large-balance (12000cr) overlay still displays explicit `cr` secondary axis unit alongside compact `k` ticks
  const largeOverlaySvg = renderToStaticMarkup(
    createElement(QuotaChart, {
      series: [{ t: 1000, kind: "server_step", codexSmoothPct: 0, codexCredits: 12000 }],
      viewMode: "overlay",
      axisMode: "unified",
      density: "std",
      autoZoom: false,
      show5h: false,
      rangeFrom: 1000,
      rangeTo: 2000,
      nowUnix: 1500,
      lang: "en",
      pools: {
        codex: { name: "Codex", remPct: 0, ratePctPerH: 0, resetUnix: 90000, credits: 12000, creditsMode: true },
        gemini: { ...emptyPool, name: "Gemini" },
        claude: { ...emptyPool, name: "Claude" },
      },
    })
  );
  assert.ok(largeOverlaySvg.includes(">cr</text>"), "large-balance overlay must display explicit cr axis unit label");

  // R16-06: historical viewport [1100, 1500] between cached 1000:500cr and live 1600:480cr stays on cr axis before history refresh
  for (const viewMode of ["buckets", "overlay"]) {
    const svg = renderToStaticMarkup(
      createElement(QuotaChart, {
        series: [{ t: 1000, kind: "server_step", codexSmoothPct: 0, codexCredits: 500 }],
        viewMode,
        axisMode: "unified",
        density: "std",
        autoZoom: false,
        show5h: false,
        rangeFrom: 1100,
        rangeTo: 1500,
        nowUnix: 1600,
        lang: "en",
        pools: {
          codex: { name: "Codex", remPct: 0, ratePctPerH: 0, resetUnix: 90000, credits: 480, creditsMode: true },
          gemini: { ...emptyPool, name: "Gemini" },
          claude: { ...emptyPool, name: "Claude" },
        },
      })
    );
    assert.ok(svg.includes("cr</text>"), `${viewMode} must keep credits axis on [1100, 1500] bridged to live 1600:480cr`);
  }

  // R17-06: Dashboard exhaustion aligns with canonical <= 504 UBP predicate (0.00501% and 0.00504% -> EXHAUSTED, 0.00505% -> ∞)
  for (const [remPct, expectExhausted] of [[0.005, true], [0.00501, true], [0.00504, true], [0.00505, false]]) {
    const html = renderToStaticMarkup(
      createElement(DashboardWindow, {
        snapshot: {
          source: "live_mem",
          fetchedAtMs: 1_000_000,
          accounts: [{
            id: "openai",
            name: "OpenAI Pro",
            activeCount: 0,
            calls1h: 0,
            calls6h: 0,
            credits: 0,
            pools: [{ ...mkLegacy(remPct), credits: 0, creditsMode: false, rateLive: 0, rate1h: 0, rate6h: 0, hoursUntilReset: 10 }],
          }],
          activeFlights: [],
          peers: [],
        },
        config: {
          mode: "detailed",
          placement: "right",
          refreshSec: 1,
          material: "solid",
          peerSyncMode: "low_bw",
          lang: "en",
          openaiName: "OpenAI Pro",
          googleName: "Google Ultra",
        },
        onRefresh: async () => {},
        onUpdateConfig: () => {},
      })
    );
    if (expectExhausted) {
      assert.ok(html.includes("EXHAUSTED"), `remPct=${remPct} must show EXHAUSTED`);
      assert.ok(!html.includes(">∞<"), `remPct=${remPct} must NOT show ∞`);
    } else {
      assert.ok(html.includes(">∞<"), `remPct=${remPct} must remain non-exhausted`);
    }
  }

  // R17-07: continuous credits hover value is invariant (490cr at t=1300) across zoomed viewports
  const seg = [{ t: 1000, v: 500 }, { t: 1600, v: 480 }];
  for (const [f, tEnd] of [[1000, 1600], [1100, 1500], [1100, 1400]]) {
    const sliced = sliceCreditsForWindow(seg, f, tEnd, 10000, 480);
    const hv = valueAtTime(sliced, 1300, isCreditsSeriesBreak, true);
    assert.ok(hv !== null && Math.abs(hv - 490) < 1e-6, `hover at 1300 on [${f},${tEnd}] must equal 490cr, got ${hv}`);
  }

  // R17-08 & R18-06 & R19-04: small authoritative recovery (both newer lastAnchorTs=1100 and same-tick replacement lastAnchorTs=1000,
  // including when the cached observation is carried in across a zoomed viewport left edge) is NOT clamped to 0%
  const smallAuth = sliceForWindow([{ t: 1000, v: 0 }], 1000, 1500, 1100, 4, true, 1100);
  assert.deepEqual(smallAuth, [{ t: 1000, v: 0 }, { t: 1100, v: 4 }]);
  const sameTickAuth = sliceForWindow([{ t: 1000, v: 0 }], 900, 1550, 1100, 4, true, 1000);
  assert.deepEqual(sameTickAuth, [{ t: 1000, v: 0 }, { t: 1100, v: 4 }]);
  const zoomedSameTickAuth = sliceForWindow([{ t: 1000, v: 0 }], 1100, 1500, 1500, 4, true, 1000);
  assert.deepEqual(zoomedSameTickAuth, [{ t: 1100, v: 0 }, { t: 1500, v: 4 }]);
  const zoomedStaleAnchor = sliceForWindow([{ t: 1000, v: 0 }], 1100, 1500, 1500, 4, true, 999);
  assert.deepEqual(zoomedStaleAnchor, [{ t: 1100, v: 0 }, { t: 1500, v: 0 }]);

  const stepSeriesR19 = [{ t: 1000, kind: "server_step", codexSmoothPct: 0, codexServerPct: 0 }];
  assert.deepEqual(
    buildCodexStepPoints(stepSeriesR19, 1100, 1500, 1500, 4, 1000),
    [{ t: 1100, v: 0 }, { t: 1500, v: 4 }]
  );
  assert.deepEqual(
    buildCodexStepPoints(stepSeriesR19, 1100, 1500, 1500, 4, 999),
    [{ t: 1100, v: 0 }, { t: 1500, v: 0 }]
  );
  assert.deepEqual(
    buildCodexStepPoints(
      [
        { t: 1000, kind: "server_step", codexServerPct: 4 },
        { t: 1200, kind: "server_step", codexServerPct: 4 },
      ],
      1100,
      1500,
      1500,
      0,
      1050
    ),
    [{ t: 1100, v: 4 }, { t: 1500, v: 4 }]
  );

  for (const viewMode of ["buckets", "overlay"]) {
    const mkProps = (rangeFrom) => ({
      series: stepSeriesR19,
      viewMode,
      axisMode: "unified",
      density: "std",
      autoZoom: false,
      show5h: false,
      rangeFrom,
      rangeTo: 1500,
      nowUnix: 1500,
      lang: "en",
      pools: {
        codex: {
          name: "Codex",
          remPct: 4,
          serverRemInt: 4,
          lastAnchorTs: 1000,
          ratePctPerH: 0,
          resetUnix: 90000,
          credits: 500,
          creditsMode: false,
        },
        gemini: { ...emptyPool, name: "Gemini" },
        claude: { ...emptyPool, name: "Claude" },
      },
    });
    const fullSvg = renderToStaticMarkup(createElement(QuotaChart, mkProps(900)));
    const zoomedSvg = renderToStaticMarkup(createElement(QuotaChart, mkProps(1100)));
    const extractPathYs = (svg, strokeRe) => {
      const m = svg.match(new RegExp(`<path[^>]*d="([^"]+)"[^>]*${strokeRe}`));
      assert.ok(m, `${viewMode} missing path matching ${strokeRe}`);
      return [...m[1].matchAll(/[ML][\d.]+,([\d.]+)|V([\d.]+)/g)].map((k) => Number(k[1] ?? k[2]));
    };
    const fullSmoothYs = extractPathYs(fullSvg, 'stroke="#4EA8DE"[^>]*stroke-width="2\\.2"');
    const zoomedSmoothYs = extractPathYs(zoomedSvg, 'stroke="#4EA8DE"[^>]*stroke-width="2\\.2"');
    assert.ok(zoomedSmoothYs.length >= 2, `${viewMode} zoomed smooth path must have >=2 points`);
    assert.equal(
      zoomedSmoothYs.at(-1),
      fullSmoothYs.at(-1),
      `${viewMode} zoomed [1100,1500] smooth endpoint Y must match [900,1500] (4%, not 0%)`
    );
    assert.ok(
      zoomedSmoothYs.at(-1) < zoomedSmoothYs[0],
      `${viewMode} zoomed smooth path must rise from 0% to 4% (${zoomedSmoothYs[0]} -> ${zoomedSmoothYs.at(-1)})`
    );
    const fullStepYs = extractPathYs(fullSvg, 'stroke="#7FC3EC"[^>]*stroke-opacity="0\\.32"');
    const zoomedStepYs = extractPathYs(zoomedSvg, 'stroke="#7FC3EC"[^>]*stroke-opacity="0\\.32"');
    assert.ok(zoomedStepYs.length >= 2, `${viewMode} zoomed staircase path must have >=2 points`);
    assert.equal(
      zoomedStepYs.at(-1),
      fullStepYs.at(-1),
      `${viewMode} zoomed [1100,1500] staircase endpoint Y must match [900,1500] (4%, not 0%)`
    );
    assert.ok(
      zoomedStepYs.at(-1) < zoomedStepYs[0],
      `${viewMode} zoomed staircase path must step up from 0% to 4% (${zoomedStepYs[0]} -> ${zoomedStepYs.at(-1)})`
    );

    // R20-02: stale live rollover (99% @ lastAnchorTs=999 < cached 1000:0%) must NOT produce a 99% dot or jump in either mode
    const staleRolloverSvg = renderToStaticMarkup(
      createElement(QuotaChart, {
        ...mkProps(1100),
        pools: {
          ...mkProps(1100).pools,
          codex: {
            ...mkProps(1100).pools.codex,
            remPct: 99,
            serverRemInt: 99,
            lastAnchorTs: 999,
          },
        },
      })
    );
    const staleSmoothYs = extractPathYs(staleRolloverSvg, 'stroke="#4EA8DE"[^>]*stroke-width="2\\.2"');
    const staleStepYs = extractPathYs(staleRolloverSvg, 'stroke="#7FC3EC"[^>]*stroke-opacity="0\\.32"');
    assert.equal(staleSmoothYs[0], staleSmoothYs.at(-1), `${viewMode} stale 99% rollover must stay flat at 0%`);
    assert.equal(staleStepYs[0], staleStepYs.at(-1), `${viewMode} stale 99% staircase must stay flat at 0%`);
    assert.equal(staleSmoothYs.at(-1), staleStepYs.at(-1), `${viewMode} stale smooth and staircase must agree on 0%`);

    // R20-03: fractional same-decisecond replacement (cached 1000.1 -> live 1000.08, both tick 10001) renders 4% in both modes
    const fracSeries = [{ t: 1000.1, kind: "server_step", codexSmoothPct: 0, codexServerPct: 0 }];
    const fracSvg = renderToStaticMarkup(
      createElement(QuotaChart, {
        ...mkProps(1100),
        series: fracSeries,
        pools: {
          ...mkProps(1100).pools,
          codex: {
            ...mkProps(1100).pools.codex,
            remPct: 4,
            serverRemInt: 4,
            lastAnchorTs: 1000.08,
          },
        },
      })
    );
    const fracSmoothYs = extractPathYs(fracSvg, 'stroke="#4EA8DE"[^>]*stroke-width="2\\.2"');
    const fracStepYs = extractPathYs(fracSvg, 'stroke="#7FC3EC"[^>]*stroke-opacity="0\\.32"');
    assert.equal(fracSmoothYs.at(-1), fullSmoothYs.at(-1), `${viewMode} same-decisecond 1000.08 recovery must reach 4%`);
    assert.equal(fracStepYs.at(-1), fullStepYs.at(-1), `${viewMode} same-decisecond 1000.08 staircase must reach 4%`);
  }

  // Direct unit checks for R20-02 (stale rollover & stale drop) and R20-03 (canonical decisecond parity)
  assert.deepEqual(sliceForWindow([{ t: 1000, v: 0 }], 1100, 1500, 1500, 99, true, 999), [
    { t: 1100, v: 0 },
    { t: 1500, v: 0 },
  ]);
  assert.deepEqual(sliceForWindow([{ t: 1000, v: 99 }], 1100, 1500, 1500, 0, true, 999), [
    { t: 1100, v: 99 },
    { t: 1500, v: 99 },
  ]);
  assert.deepEqual(sliceForWindow([{ t: 1000.1, v: 0 }], 1100, 1500, 1500, 4, true, 1000.08), [
    { t: 1100, v: 0 },
    { t: 1500, v: 4 },
  ]);
  assert.deepEqual(sliceForWindow([{ t: 1000.1, v: 0 }], 1100, 1500, 1500, 99, true, 1000.04), [
    { t: 1100, v: 0 },
    { t: 1500, v: 0 },
  ]);
  assert.deepEqual(
    buildCodexStepPoints([{ t: 1000.1, kind: "server_step", codexServerPct: 0 }], 1100, 1500, 1500, 4, 1000.08),
    [{ t: 1100, v: 0 }, { t: 1500, v: 4 }]
  );
  assert.deepEqual(
    buildCodexStepPoints([{ t: 1000.1, kind: "server_step", codexServerPct: 0 }], 1100, 1500, 1500, 4, 1000.04),
    [{ t: 1100, v: 0 }, { t: 1500, v: 0 }]
  );

  // R21-03: unrelated AGY poll (1100) or Codex debit (1100) must NOT suppress a legitimate Codex rollover (1050) or live debit (unchanged anchor 1000)
  const agyMixedSeries = [
    { t: 1000, kind: "server_step", codexSmoothPct: 0, codexServerPct: 0 },
    { t: 1100, kind: "agy_poll", codexSmoothPct: 0, codexServerPct: 0 },
  ];
  assert.deepEqual(
    buildCodexStepPoints(agyMixedSeries, 900, 1500, 1500, 99, 1050),
    [{ t: 1000, v: 0 }, { t: 1500, v: 99 }]
  );
  assert.deepEqual(
    buildCodexStepPoints(agyMixedSeries, 900, 1500, 1500, 99, 999),
    [{ t: 1000, v: 0 }, { t: 1500, v: 0 }]
  );
  const debitMixedSeries = [
    { t: 1000, kind: "server_step", codexSmoothPct: 80, codexServerPct: 80, codexAnchorTs: 1000 },
    { t: 1100, kind: "codex_debit", codexSmoothPct: 79.5, codexServerPct: 80, codexAnchorTs: 1000 },
    { t: 1200, kind: "agy_poll", codexSmoothPct: 79.5, codexServerPct: 80, codexAnchorTs: 1000 },
  ];
  for (const viewMode of ["buckets", "overlay"]) {
    const extractPathYsLocal = (svg, strokeRe) => {
      const m = svg.match(new RegExp(`<path[^>]*d="([^"]+)"[^>]*${strokeRe}`));
      assert.ok(m, `${viewMode} missing path matching ${strokeRe}`);
      return [...m[1].matchAll(/[ML][\d.]+,([\d.]+)|V([\d.]+)/g)].map((k) => Number(k[1] ?? k[2]));
    };
    const rolloverSvg = renderToStaticMarkup(
      createElement(QuotaChart, {
        series: agyMixedSeries,
        viewMode,
        axisMode: "unified",
        density: "std",
        autoZoom: false,
        show5h: false,
        rangeFrom: 900,
        rangeTo: 1500,
        nowUnix: 1500,
        lang: "en",
        pools: {
          codex: {
            name: "Codex",
            remPct: 99,
            serverRemInt: 99,
            lastAnchorTs: 1050,
            ratePctPerH: 0,
            resetUnix: 90000,
            credits: 500,
            creditsMode: false,
          },
          gemini: { ...emptyPool, name: "Gemini" },
          claude: { ...emptyPool, name: "Claude" },
        },
      })
    );
    const stepYs = extractPathYsLocal(rolloverSvg, 'stroke="#7FC3EC"[^>]*stroke-opacity="0\\.32"');
    assert.ok(stepYs.at(-1) < stepYs[0], `${viewMode} AGY sample at 1100 must not suppress 1050->99% staircase rollover`);
    // Smooth series must render live 99% dot/point (above 0%) rather than staying clamped at 0%
    const smoothM = rolloverSvg.match(/<path[^>]*d="([^"]+)"[^>]*stroke="#4EA8DE"[^>]*stroke-width="2\.2"/);
    const isolatedDotM = rolloverSvg.match(/<circle[^>]*cy="([^"]+)"[^>]*fill="#4EA8DE"/);
    assert.ok(isolatedDotM, `${viewMode} 1050->99% rollover must render isolated 99% live dot above 0%`);
    assert.ok(Number(isolatedDotM[1]) < stepYs[0], `${viewMode} 1050->99% live dot must sit above 0% (${isolatedDotM[1]} vs ${stepYs[0]})`);
    if (smoothM) {
      const sYs = [...smoothM[1].matchAll(/[ML][\d.]+,([\d.]+)/g)].map((k) => Number(k[1]));
      assert.ok(sYs.length >= 2, `${viewMode} smooth path must remain valid`);
    }

    // Live debit drop (79.5 -> 79.0) with unchanged official anchor 1000 must still apply after debit@1100 + AGY@1200
    const debitSvg = renderToStaticMarkup(
      createElement(QuotaChart, {
        series: debitMixedSeries,
        viewMode,
        axisMode: "unified",
        density: "std",
        autoZoom: false,
        show5h: false,
        rangeFrom: 900,
        rangeTo: 1500,
        nowUnix: 1500,
        lang: "en",
        pools: {
          codex: {
            name: "Codex",
            remPct: 79.0,
            serverRemInt: 80,
            lastAnchorTs: 1000,
            ratePctPerH: 0,
            resetUnix: 90000,
            credits: 500,
            creditsMode: false,
          },
          gemini: { ...emptyPool, name: "Gemini" },
          claude: { ...emptyPool, name: "Claude" },
        },
      })
    );
    const debitYs = extractPathYsLocal(debitSvg, 'stroke="#4EA8DE"[^>]*stroke-width="2\\.2"');
    assert.ok(debitYs.at(-1) > debitYs.at(-2), `${viewMode} live debit drop 79.5->79.0 must descend even when lastAnchorTs stays 1000`);

    // R21-04: stale live credits (490cr @ lastAnchorTs=999 < cached 450cr @ 1000) must stay flat at 450cr in both modes
    const mkCreditsProps = (liveAnchorTs) => ({
      series: [{ t: 1000, kind: "server_step", codexSmoothPct: 0, codexServerPct: 0, codexCredits: 450, codexCreditsTs: 1000 }],
      viewMode,
      axisMode: "unified",
      density: "std",
      autoZoom: false,
      show5h: false,
      rangeFrom: 900,
      rangeTo: 1500,
      nowUnix: 1500,
      lang: "en",
      pools: {
        codex: {
          name: "Codex",
          remPct: 0,
          serverRemInt: 0,
          lastAnchorTs: liveAnchorTs,
          ratePctPerH: 0,
          resetUnix: 90000,
          credits: 490,
          creditsMode: true,
          creditsRatePerH: 0,
        },
        gemini: { ...emptyPool, name: "Gemini" },
        claude: { ...emptyPool, name: "Claude" },
      },
    });
    const staleCrSvg = renderToStaticMarkup(createElement(QuotaChart, mkCreditsProps(999)));
    const freshCrSvg = renderToStaticMarkup(createElement(QuotaChart, mkCreditsProps(1050)));
    const staleCrYs = extractPathYsLocal(staleCrSvg, 'stroke="#F59E0B"[^>]*stroke-width="2\\.2"');
    const freshCrYs = extractPathYsLocal(freshCrSvg, 'stroke="#F59E0B"[^>]*stroke-width="2\\.2"');
    assert.equal(staleCrYs[0], staleCrYs.at(-1), `${viewMode} stale 490cr @ 999 must hold flat 450cr, not rise`);
    assert.ok(freshCrYs.at(-1) < freshCrYs[0], `${viewMode} fresh 490cr @ 1050 must rise from 450cr to 490cr`);
  }

  // Direct unit checks for R21-04 (credits freshness + canonical deciseconds + historical immunity)
  assert.deepEqual(sliceCreditsForWindow([{ t: 1000, v: 450 }], 900, 1500, 1500, 490, 999), [
    { t: 1000, v: 450 },
    { t: 1500, v: 450 },
  ]);
  assert.deepEqual(sliceCreditsForWindow([{ t: 1000, v: 450 }], 900, 1500, 1500, 490, 1050), [
    { t: 1000, v: 450 },
    { t: 1500, v: 490 },
  ]);
  assert.deepEqual(sliceCreditsForWindow([{ t: 1000.1, v: 450 }], 900, 1500, 1500, 490, 1000.08), [
    { t: 1000.1, v: 450 },
    { t: 1500, v: 490 },
  ]);
  assert.deepEqual(sliceCreditsForWindow([{ t: 1000.1, v: 450 }], 900, 1500, 1500, 490, 1000.04), [
    { t: 1000.1, v: 450 },
    { t: 1500, v: 450 },
  ]);
  assert.deepEqual(sliceCreditsForWindow([{ t: 1000, v: 450 }], 900, 1200, 1500, 490, 999), [
    { t: 1000, v: 450 },
  ]);

  // R22-02: fresh Codex live debit drop (79.5% -> 79.0% with unchanged lastAnchorTs=1000) applies immediately at nowUnix=1100, 1101, 1102, 1103
  assert.deepEqual(
    sliceForWindow([{ t: 1000, v: 80 }, { t: 1100, v: 79.5 }], 900, 1500, 1100, 79.0, true, 1000, 1000),
    [{ t: 1000, v: 80 }, { t: 1100, v: 79.0 }]
  );
  assert.deepEqual(
    sliceForWindow([{ t: 1000, v: 80 }, { t: 1100, v: 79.5 }], 900, 1500, 1101, 79.0, true, 1000, 1000),
    [{ t: 1000, v: 80 }, { t: 1100, v: 79.5 }, { t: 1101, v: 79.0 }]
  );
  assert.deepEqual(
    sliceForWindow([{ t: 1000, v: 80 }, { t: 1100, v: 79.5 }], 900, 1500, 1102, 79.0, true, 1000, 1000),
    [{ t: 1000, v: 80 }, { t: 1100, v: 79.5 }, { t: 1102, v: 79.0 }]
  );
  // Stale live debit (lastAnchorTs=999 < 1000) stays rejected at all four timestamps
  for (const nowTs of [1100, 1101, 1102, 1103]) {
    const res = sliceForWindow([{ t: 1000, v: 80 }, { t: 1100, v: 79.5 }], 900, 1500, nowTs, 79.0, true, 999, 1000);
    assert.equal(res.at(-1)?.v, 79.5, `stale live drop must be rejected at nowUnix=${nowTs}`);
  }
  const r22DebitSeries = [
    { t: 1000, kind: "server_step", codexSmoothPct: 80, codexServerPct: 80, codexAnchorTs: 1000 },
    { t: 1100, kind: "codex_debit", codexSmoothPct: 79.5, codexServerPct: 80, codexAnchorTs: 1000 },
  ];
  const r22ConfirmSeries = [
    { t: 1000, kind: "server_step", codexSmoothPct: 80, codexServerPct: 80, codexAnchorTs: 1000 },
    { t: 1040, kind: "codex_debit", codexSmoothPct: 79.01, codexServerPct: 80, codexAnchorTs: 1000 },
    { t: 1100, kind: "server_step", codexSmoothPct: 79.01, codexServerPct: 80, codexAnchorTs: 1100 },
  ];
  for (const viewMode of ["buckets", "overlay"]) {
    const extractSmoothYs = (svg) => {
      const m = svg.match(/<path[^>]*d="([^"]+)"[^>]*stroke="#4EA8DE"[^>]*stroke-width="2\.2"/);
      assert.ok(m, `${viewMode} missing Codex smooth path`);
      return [...m[1].matchAll(/[ML][\d.]+,([\d.]+)/g)].map((k) => Number(k[1]));
    };
    for (const nowTs of [1100, 1101, 1102, 1103]) {
      const mkR22 = (liveRem) =>
        renderToStaticMarkup(
          createElement(QuotaChart, {
            series: r22DebitSeries,
            viewMode,
            axisMode: "unified",
            density: "std",
            autoZoom: true,
            show5h: false,
            rangeFrom: 900,
            rangeTo: 1500,
            nowUnix: nowTs,
            lang: "en",
            pools: {
              codex: {
                name: "Codex",
                remPct: liveRem,
                serverRemInt: 80,
                lastAnchorTs: 1000,
                ratePctPerH: 0,
                resetUnix: 90000,
                credits: 500,
                creditsMode: false,
              },
              gemini: { ...emptyPool, name: "Gemini" },
              claude: { ...emptyPool, name: "Claude" },
            },
          })
        );
      const dropYs = extractSmoothYs(mkR22(79.0));
      const flatYs = extractSmoothYs(mkR22(79.5));
      assert.notEqual(
        dropYs.at(-1),
        flatYs.at(-1),
        `${viewMode} fresh live drop 79.5->79.0 must render distinctly at nowUnix=${nowTs}`
      );
      assert.ok(
        dropYs.at(-1) > flatYs.at(-1),
        `${viewMode} fresh live drop 79.0% must sit lower than 79.5% at nowUnix=${nowTs}`
      );
    }

    // R22-03 frontend parity: plateau confirmation point at 1100 (codexAnchorTs=1100) keeps chart flat at 79.01% against stale 78% @ 1000
    const confirmSvg = renderToStaticMarkup(
      createElement(QuotaChart, {
        series: r22ConfirmSeries,
        viewMode,
        axisMode: "unified",
        density: "std",
        autoZoom: true,
        show5h: false,
        rangeFrom: 900,
        rangeTo: 1500,
        nowUnix: 1500,
        lang: "en",
        pools: {
          codex: {
            name: "Codex",
            remPct: 78.0,
            serverRemInt: 80,
            lastAnchorTs: 1000,
            ratePctPerH: 0,
            resetUnix: 90000,
            credits: 500,
            creditsMode: false,
          },
          gemini: { ...emptyPool, name: "Gemini" },
          claude: { ...emptyPool, name: "Claude" },
        },
      })
    );
    const confirmYs = extractSmoothYs(confirmSvg);
    assert.equal(
      confirmYs.at(-1),
      confirmYs.at(-2),
      `${viewMode} confirmation at 1100 must keep chart flat at 79.01% against stale 78% @ 1000`
    );

    // R23-02: stale creditsMode=true @ lastAnchorTs=1000 must NOT hide a confirmed 99% rollover @ 1100
    const staleModeRolloverSvg = renderToStaticMarkup(
      createElement(QuotaChart, {
        series: [
          { t: 1000, kind: "server_step", codexSmoothPct: 0, codexServerPct: 0, codexCredits: 500, codexAnchorTs: 1000, codexCreditsTs: 1000 },
          { t: 1100, kind: "server_step", codexSmoothPct: 99, codexServerPct: 99, codexCredits: 500, codexAnchorTs: 1100, codexCreditsTs: 1100 },
        ],
        viewMode,
        axisMode: "unified",
        density: "std",
        autoZoom: false,
        show5h: false,
        rangeFrom: 900,
        rangeTo: 1200,
        nowUnix: 1200,
        lang: "en",
        pools: {
          codex: {
            name: "Codex",
            remPct: 0,
            serverRemInt: 0,
            lastAnchorTs: 1000,
            ratePctPerH: 0,
            resetUnix: 90000,
            credits: 500,
            creditsMode: true,
          },
          gemini: { ...emptyPool, name: "Gemini" },
          claude: { ...emptyPool, name: "Claude" },
        },
      })
    );
    assert.ok(!staleModeRolloverSvg.includes("cr</text>"), `${viewMode} stale creditsMode=true @ 1000 must NOT switch to credits axis after 99% @ 1100`);
    assert.ok(staleModeRolloverSvg.includes('stroke="#4EA8DE"'), `${viewMode} confirmed 99% rollover must render percentage curve`);

    // R23-02 converse: stale creditsMode=false @ 1000 must NOT hide a confirmed exhausted credits window (1000:0%/500cr, 1100:0%/490cr)
    const staleModeExhaustedSvg = renderToStaticMarkup(
      createElement(QuotaChart, {
        series: [
          { t: 1000, kind: "server_step", codexSmoothPct: 0, codexServerPct: 0, codexCredits: 500, codexAnchorTs: 1000, codexCreditsTs: 1000 },
          { t: 1100, kind: "server_step", codexSmoothPct: 0, codexServerPct: 0, codexCredits: 490, codexAnchorTs: 1100, codexCreditsTs: 1100 },
        ],
        viewMode,
        axisMode: "unified",
        density: "std",
        autoZoom: false,
        show5h: false,
        rangeFrom: 900,
        rangeTo: 1200,
        nowUnix: 1200,
        lang: "en",
        pools: {
          codex: {
            name: "Codex",
            remPct: 5,
            serverRemInt: 5,
            lastAnchorTs: 1000,
            ratePctPerH: 0,
            resetUnix: 90000,
            credits: 500,
            creditsMode: false,
          },
          gemini: { ...emptyPool, name: "Gemini" },
          claude: { ...emptyPool, name: "Claude" },
        },
      })
    );
    assert.ok(staleModeExhaustedSvg.includes("cr</text>"), `${viewMode} stale creditsMode=false @ 1000 must NOT hide confirmed exhausted credits window`);
  }

  // R23-03 & R24-05: percentage forecast must start from the freshness-filtered 79.01% endpoint with zero X/Y discontinuity at nowUnix=1100, 1101, 1102, 1103, 1200
  for (const nowTs of [1100, 1101, 1102, 1103, 1200]) {
    const forecastSvg = renderToStaticMarkup(
      createElement(QuotaChart, {
        series: r22ConfirmSeries,
        viewMode: "buckets",
        axisMode: "unified",
        density: "std",
        autoZoom: true,
        show5h: false,
        rangeFrom: 900,
        rangeTo: 1800,
        nowUnix: nowTs,
        lang: "en",
        pools: {
          codex: {
            name: "Codex",
            remPct: 78.0,
            serverRemInt: 80,
            lastAnchorTs: 1000,
            ratePctPerH: 6.0,
            resetUnix: 90000,
            credits: 500,
            creditsMode: false,
          },
          gemini: { ...emptyPool, name: "Gemini" },
          claude: { ...emptyPool, name: "Claude" },
        },
      })
    );
    const solidM = forecastSvg.match(/<path[^>]*d="([^"]+)"[^>]*stroke="#4EA8DE"[^>]*stroke-width="2\.2"/);
    const windowM = forecastSvg.match(/<path[^>]*d="([^"]+)"[^>]*stroke="#4EA8DE"[^>]*data-forecast="window"/);
    assert.ok(solidM && windowM, `buckets must render both Codex solid trajectory and window forecast at nowUnix=${nowTs}`);
    const solidEnd = [...solidM[1].matchAll(/[ML]([\d.]+),([\d.]+)/g)].at(-1);
    const windowStart = [...windowM[1].matchAll(/M([\d.]+),([\d.]+)/g)][0];
    assert.equal(windowStart[1], solidEnd[1], `forecast opening X must match solid trajectory endpoint X at nowUnix=${nowTs}`);
    assert.equal(windowStart[2], solidEnd[2], `forecast opening Y must match solid 79.01% endpoint Y at nowUnix=${nowTs}`);
  }

  // R25-04: monotonic stateRev lets a valid incarnation withdrawal (1010 -> 1000) invalidate obsolete history and switch axis cleanly
  // while keeping stale-live protection when stateRev < historyCodexStateRev or stateRev is omitted
  for (const viewMode of ["buckets", "overlay"]) {
    // 1) Withdrawal 1010:99% -> 1000:0%/500cr (creditsMode=true) with live stateRev=2 > history rev=1 -> switches to cr axis immediately
    const withdrawToCreditsSvg = renderToStaticMarkup(
      createElement(QuotaChart, {
        series: [
          { t: 1000, kind: "server_step", codexSmoothPct: 0, codexServerPct: 0, codexCredits: 500, codexAnchorTs: 1000, codexCreditsTs: 1000 },
          { t: 1010, kind: "server_step", codexSmoothPct: 99, codexServerPct: 99, codexCredits: 500, codexAnchorTs: 1010, codexCreditsTs: 1010 },
        ],
        historyCodexStateRev: 1,
        viewMode,
        axisMode: "unified",
        density: "std",
        autoZoom: false,
        show5h: false,
        rangeFrom: 600,
        rangeTo: 1020,
        nowUnix: 1020,
        lang: "en",
        pools: {
          codex: {
            name: "Codex",
            remPct: 0,
            serverRemInt: 0,
            lastAnchorTs: 1000,
            stateRev: 2,
            ratePctPerH: 0,
            resetUnix: 90000,
            credits: 500,
            creditsMode: true,
          },
          gemini: { ...emptyPool, name: "Gemini" },
          claude: { ...emptyPool, name: "Claude" },
        },
      })
    );
    assert.ok(withdrawToCreditsSvg.includes("cr</text>"), `${viewMode} valid withdrawal rev 2 > 1 must render cr axis`);

    // 2) Inverse withdrawal 1010:0% -> 1000:99% (creditsMode=false) with live stateRev=2 > history rev=1 -> invalidates obsolete 1010:0% and renders 99% on % axis
    const withdrawToPctSvg = renderToStaticMarkup(
      createElement(QuotaChart, {
        series: [
          { t: 1000, kind: "server_step", codexSmoothPct: 99, codexServerPct: 99, codexCredits: 500, codexAnchorTs: 1000, codexCreditsTs: 1000 },
          { t: 1010, kind: "server_step", codexSmoothPct: 0, codexServerPct: 0, codexCredits: 500, codexAnchorTs: 1010, codexCreditsTs: 1010 },
        ],
        historyCodexStateRev: 1,
        viewMode,
        axisMode: "unified",
        density: "std",
        autoZoom: false,
        show5h: false,
        rangeFrom: 600,
        rangeTo: 1020,
        nowUnix: 1020,
        lang: "en",
        pools: {
          codex: {
            name: "Codex",
            remPct: 99,
            serverRemInt: 99,
            lastAnchorTs: 1000,
            stateRev: 2,
            ratePctPerH: 0,
            resetUnix: 90000,
            credits: 500,
            creditsMode: false,
          },
          gemini: { ...emptyPool, name: "Gemini" },
          claude: { ...emptyPool, name: "Claude" },
        },
      })
    );
    assert.ok(!withdrawToPctSvg.includes("cr</text>"), `${viewMode} inverse withdrawal rev 2 > 1 must render % axis`);
    const invM = withdrawToPctSvg.match(/<path[^>]*d="([^"]+)"[^>]*stroke="#4EA8DE"[^>]*stroke-width="2\.2"/);
    assert.ok(invM, `${viewMode} inverse withdrawal must render Codex percentage curve`);
    const invYs = [...invM[1].matchAll(/[ML][\d.]+,([\d.]+)/g)].map((k) => Number(k[1]));
    assert.equal(invYs[0], invYs.at(-1), `${viewMode} obsolete 1010:0% must be invalidated so line stays flat at 99%`);

    // 3) Strictly older live stateRev=1 < history rev=2 stays rejected as stale
    const staleRevSvg = renderToStaticMarkup(
      createElement(QuotaChart, {
        series: [
          { t: 1000, kind: "server_step", codexSmoothPct: 0, codexServerPct: 0, codexCredits: 500, codexAnchorTs: 1000, codexCreditsTs: 1000 },
          { t: 1010, kind: "server_step", codexSmoothPct: 99, codexServerPct: 99, codexCredits: 500, codexAnchorTs: 1010, codexCreditsTs: 1010 },
        ],
        historyCodexStateRev: 2,
        viewMode,
        axisMode: "unified",
        density: "std",
        autoZoom: false,
        show5h: false,
        rangeFrom: 600,
        rangeTo: 1020,
        nowUnix: 1020,
        lang: "en",
        pools: {
          codex: {
            name: "Codex",
            remPct: 0,
            serverRemInt: 0,
            lastAnchorTs: 1000,
            stateRev: 1,
            ratePctPerH: 0,
            resetUnix: 90000,
            credits: 500,
            creditsMode: true,
          },
          gemini: { ...emptyPool, name: "Gemini" },
          claude: { ...emptyPool, name: "Claude" },
        },
      })
    );
    assert.ok(!staleRevSvg.includes("cr</text>"), `${viewMode} stale live rev 1 < 2 must stay rejected on % axis`);
  }

  // R25-05: half-away-from-zero credit rate rounding parity with Rust tray formatter
  assert.equal(fmtCreditsRate(100.5, true), "-101cr/h");
  assert.equal(fmtCreditsRate(12.5, true), "-13cr/h");
  assert.equal(fmtCreditsRate(9.45, true), "-9.5cr/h");
  assert.equal(fmtCreditsRate(12450, true), "-12.5kcr/h");

  // R26-01: withdrawal that ALSO replaces winner at surviving timestamp 1000 (0%/450cr -> 99%/500cr) renders flat 99% in buckets & overlay (unified & reset_align)
  for (const viewMode of ["buckets", "overlay"]) {
    for (const axisMode of ["unified", "reset_align"]) {
      const r2601Svg = renderToStaticMarkup(
        createElement(QuotaChart, {
          series: [
            { t: 900, kind: "server_step", codexSmoothPct: 99, codexServerPct: 99, codexCredits: 500, codexAnchorTs: 900, codexCreditsTs: 900 },
            { t: 1000, kind: "server_step", codexSmoothPct: 0, codexServerPct: 0, codexCredits: 450, codexAnchorTs: 1000, codexCreditsTs: 1000 },
            { t: 1010, kind: "server_step", codexSmoothPct: 0, codexServerPct: 0, codexCredits: 450, codexAnchorTs: 1010, codexCreditsTs: 1010 },
          ],
          historyCodexStateRev: 1,
          viewMode,
          axisMode,
          density: "std",
          autoZoom: false,
          show5h: false,
          rangeFrom: 800,
          rangeTo: 1100,
          nowUnix: 1020,
          lang: "en",
          pools: {
            codex: {
              name: "Codex",
              remPct: 99,
              serverRemInt: 99,
              lastAnchorTs: 1000,
              stateRev: 2,
              ratePctPerH: 0,
              resetUnix: 10000,
              credits: 500,
              creditsMode: false,
            },
            gemini: { ...emptyPool, name: "Gemini" },
            claude: { ...emptyPool, name: "Claude" },
          },
        })
      );
      const m = r2601Svg.match(/<path[^>]*d="([^"]+)"[^>]*stroke="#4EA8DE"[^>]*stroke-width="2\.2"/);
      assert.ok(m, `R26-01 ${viewMode}/${axisMode} must render Codex percentage curve`);
      const ys = [...m[1].matchAll(/[ML][\d.]+,([\d.]+)/g)].map((k) => Number(k[1]));
      assert.ok(ys.length >= 2 && ys.every((y) => y === ys[0]), `R26-01 ${viewMode}/${axisMode} must stay flat at 99% without dropping to superseded 0% @ 1000, got ${ys}`);
    }
  }

  // R26-02: stale resetUnix (1005 < confirmed rollover 1010) must NOT clip reset_align / reset_split viewport or hide 99% rollover (both with stateRev and legacy omitted stateRev)
  for (const useRev of [true, false]) {
    for (const viewMode of ["buckets", "overlay"]) {
      for (const axisMode of ["unified", "reset_align", "reset_split"]) {
        const r2602Svg = renderToStaticMarkup(
          createElement(QuotaChart, {
            series: [
              { t: 1000, kind: "server_step", codexSmoothPct: 0, codexServerPct: 0, codexCredits: 500, codexAnchorTs: 1000, codexCreditsTs: 1000 },
              { t: 1010, kind: "server_step", codexSmoothPct: 99, codexServerPct: 99, codexCredits: 500, codexAnchorTs: 1010, codexCreditsTs: 1010 },
            ],
            ...(useRev ? { historyCodexStateRev: 2 } : {}),
            viewMode,
            axisMode,
            density: "std",
            autoZoom: false,
            show5h: false,
            rangeFrom: 900,
            rangeTo: 1020,
            nowUnix: 1020,
            lang: "en",
            pools: {
              codex: {
                name: "Codex",
                remPct: 0,
                serverRemInt: 0,
                lastAnchorTs: 1000,
                ...(useRev ? { stateRev: 1 } : {}),
                ratePctPerH: 0,
                resetUnix: 1005,
                credits: 500,
                creditsMode: true,
              },
              gemini: { ...emptyPool, name: "Gemini" },
              claude: { ...emptyPool, name: "Claude" },
            },
          })
        );
        assert.ok(
          !r2602Svg.includes("cr</text>"),
          `R26-02 (useRev=${useRev}) ${viewMode}/${axisMode} stale resetUnix=1005 must NOT hide confirmed 99% @ 1010 on credits axis`
        );
      }
    }
  }

  // R26-03: continuous 1.0s revision advances with 1.2s history fetch latency must NOT starve history commits
  const { createCoalescedHistoryLoader } = await server.ssrLoadModule("/src/components/DashboardWindow.tsx");
  let liveRev = 100;
  let committedRev = 100;
  let commits = 0;
  let requestsIssued = 0;
  const inflight = [];
  const loader = createCoalescedHistoryLoader(
    async (h) => {
      requestsIssued += 1;
      const snapRev = liveRev;
      return await new Promise((resolve) => {
        inflight.push({ completeAt: nowSim + 1.2, resolve: () => resolve({ t: nowSim, hours: h, codexStateRev: snapRev, series: [], recentDebits: [] }) });
      });
    },
    (b) => {
      commits += 1;
      committedRev = b.codexStateRev ?? committedRev;
    }
  );
  let nowSim = 0;
  for (let step = 1; step <= 360; step++) {
    nowSim = step / 10;
    // Complete any due fetches first
    for (let i = inflight.length - 1; i >= 0; i--) {
      if (inflight[i].completeAt <= nowSim + 1e-9) {
        const item = inflight.splice(i, 1)[0];
        item.resolve();
        await Promise.resolve();
        await Promise.resolve();
      }
    }
    // Live revision advances once per second
    if (step % 10 === 0) {
      liveRev += 1;
      if (liveRev > committedRev) {
        void loader(168);
      }
    }
  }
  // Drain final in-flight fetch
  while (inflight.length > 0) {
    const item = inflight.shift();
    item.resolve();
    await Promise.resolve();
    await Promise.resolve();
  }
  assert.ok(commits >= 20, `R26-03 coalesced loader must commit continuously without starvation (commits=${commits}, issued=${requestsIssued})`);
  assert.equal(committedRev, liveRev, `R26-03 history must catch up to final liveRev=${liveRev}, got ${committedRev}`);

  // R27-01: skew-clamped replacement (plotted t=999, codexAnchorTs=1000, 0%/450cr -> live 99%/500cr @ 1000) renders flat 99% across all view/axis modes
  for (const viewMode of ["buckets", "overlay"]) {
    for (const axisMode of ["unified", "reset_align", "reset_split"]) {
      const r2701Svg = renderToStaticMarkup(
        createElement(QuotaChart, {
          series: [
            { t: 900, kind: "server_step", codexSmoothPct: 99, codexServerPct: 99, codexCredits: 500, codexAnchorTs: 900, codexCreditsTs: 900 },
            { t: 999, kind: "server_step", codexSmoothPct: 0, codexServerPct: 0, codexCredits: 450, codexAnchorTs: 1000, codexCreditsTs: 1000 },
          ],
          historyCodexStateRev: 1,
          viewMode,
          axisMode,
          density: "std",
          autoZoom: false,
          show5h: false,
          rangeFrom: 800,
          rangeTo: 1100,
          nowUnix: 1001,
          lang: "en",
          pools: {
            codex: {
              name: "Codex",
              remPct: 99,
              serverRemInt: 99,
              lastAnchorTs: 1000,
              stateRev: 2,
              ratePctPerH: 0,
              resetUnix: 605800,
              credits: 500,
              creditsMode: false,
            },
            gemini: { ...emptyPool, name: "Gemini" },
            claude: { ...emptyPool, name: "Claude" },
          },
        })
      );
      const m = r2701Svg.match(/<path[^>]*d="([^"]+)"[^>]*stroke="#4EA8DE"[^>]*stroke-width="2\.2"/);
      assert.ok(m, `R27-01 ${viewMode}/${axisMode} must render Codex percentage curve`);
      const ys = [...m[1].matchAll(/[ML][\d.]+,([\d.]+)/g)].map((k) => Number(k[1]));
      assert.ok(
        ys.length >= 2 && ys.every((y) => y === ys[0]),
        `R27-01 ${viewMode}/${axisMode} skew-clamped replacement must stay flat at 99%, got ${ys}`
      );
      assert.ok(!r2701Svg.includes("cr</text>"), `R27-01 ${viewMode}/${axisMode} must not render cr axis`);
    }
  }

  // R27-02: fresh rollover carrying expired resetUnix (1005 < confirmed 1010) with equal live & history rev must NOT clip into credits axis
  for (const viewMode of ["buckets", "overlay"]) {
    for (const axisMode of ["unified", "reset_align", "reset_split"]) {
      const r2702Svg = renderToStaticMarkup(
        createElement(QuotaChart, {
          series: [
            { t: 1000, kind: "server_step", codexSmoothPct: 0, codexServerPct: 0, codexCredits: 500, codexAnchorTs: 1000, codexCreditsTs: 1000 },
            { t: 1010, kind: "server_step", codexSmoothPct: 99, codexServerPct: 99, codexCredits: 500, codexAnchorTs: 1010, codexCreditsTs: 1010 },
          ],
          historyCodexStateRev: 2,
          viewMode,
          axisMode,
          density: "std",
          autoZoom: false,
          show5h: false,
          rangeFrom: 900,
          rangeTo: 1020,
          nowUnix: 1020,
          lang: "en",
          pools: {
            codex: {
              name: "Codex",
              remPct: 99,
              serverRemInt: 99,
              lastAnchorTs: 1010,
              stateRev: 2,
              ratePctPerH: 0,
              resetUnix: 1005,
              credits: 500,
              creditsMode: false,
            },
            gemini: { ...emptyPool, name: "Gemini" },
            claude: { ...emptyPool, name: "Claude" },
          },
        })
      );
      assert.ok(
        !r2702Svg.includes("cr</text>"),
        `R27-02 ${viewMode}/${axisMode} expired resetUnix=1005 must NOT clip fresh rollover @ 1010 into cr axis`
      );
      assert.ok(
        r2702Svg.includes('stroke="#4EA8DE"'),
        `R27-02 ${viewMode}/${axisMode} must render Codex % trajectory`
      );
    }
  }

  // R27-03: when viewport includes nowUnix, history advancing ahead of live (liveRev=2 < histRev=3) must NOT oscillate off cr axis
  const r2703Cases = [
    {
      label: "paid deduction",
      series: [
        { t: 800, kind: "server_step", codexSmoothPct: 4, codexServerPct: 4, codexCredits: 500, codexAnchorTs: 800, codexCreditsTs: 800 },
        { t: 900, kind: "server_step", codexSmoothPct: 0, codexServerPct: 0, codexCredits: 500, codexAnchorTs: 900, codexCreditsTs: 900 },
        { t: 1010, kind: "server_step", codexSmoothPct: 0, codexServerPct: 0, codexCredits: 490, codexAnchorTs: 1010, codexCreditsTs: 1010 },
      ],
    },
    {
      label: "debit-only rev advance",
      series: [
        { t: 800, kind: "server_step", codexSmoothPct: 4, codexServerPct: 4, codexCredits: 500, codexAnchorTs: 800, codexCreditsTs: 800 },
        { t: 900, kind: "server_step", codexSmoothPct: 0, codexServerPct: 0, codexCredits: 500, codexAnchorTs: 900, codexCreditsTs: 900 },
        { t: 1010, kind: "debit", codexSmoothPct: 0, codexServerPct: 0, codexAnchorTs: 900 },
      ],
    },
  ];
  for (const tc of r2703Cases) {
    for (const liveRevVal of [2, 3]) {
      for (const viewMode of ["buckets", "overlay"]) {
        const r2703Svg = renderToStaticMarkup(
          createElement(QuotaChart, {
            series: tc.series,
            historyCodexStateRev: 3,
            viewMode,
            axisMode: "unified",
            density: "std",
            autoZoom: false,
            show5h: false,
            rangeFrom: 750,
            rangeTo: 1050,
            nowUnix: 1020,
            lang: "en",
            pools: {
              codex: {
                name: "Codex",
                remPct: 0,
                serverRemInt: 0,
                lastAnchorTs: 900,
                stateRev: liveRevVal,
                ratePctPerH: 0,
                resetUnix: 605800,
                credits: 500,
                creditsMode: true,
              },
              gemini: { ...emptyPool, name: "Gemini" },
              claude: { ...emptyPool, name: "Claude" },
            },
          })
        );
        assert.ok(
          r2703Svg.includes("cr</text>"),
          `R27-03 (${tc.label}, liveRev=${liveRevVal}/histRev=3, ${viewMode}) must stay on cr axis without oscillating to %`
        );
      }
    }
    // Genuinely historical viewport (to < nowUnix) still enforces whole-window exhaustion (800 has 4% -> stays on %)
    const r2703HistSvg = renderToStaticMarkup(
      createElement(QuotaChart, {
        series: tc.series,
        historyCodexStateRev: 3,
        viewMode: "buckets",
        axisMode: "unified",
        density: "std",
        autoZoom: false,
        show5h: false,
        rangeFrom: 750,
        rangeTo: 1050,
        nowUnix: 5000,
        lang: "en",
        pools: {
          codex: {
            name: "Codex",
            remPct: 0,
            serverRemInt: 0,
            lastAnchorTs: 900,
            stateRev: 2,
            ratePctPerH: 0,
            resetUnix: 605800,
            credits: 500,
            creditsMode: true,
          },
          gemini: { ...emptyPool, name: "Gemini" },
          claude: { ...emptyPool, name: "Claude" },
        },
      })
    );
    assert.ok(
      !r2703HistSvg.includes("cr</text>"),
      `R27-03 (${tc.label}) genuinely historical viewport containing 4% must remain on % axis`
    );
  }

  // R28-01: final credit deduction to 0cr (3510s ago, still inside backend 1h burn rate) must NOT oscillate cr -> % -> cr when histRev > liveRev
  const r2801Series = [
    { t: 800, kind: "server_step", codexSmoothPct: 4, codexServerPct: 4, codexCredits: 500, codexAnchorTs: 800, codexCreditsTs: 800 },
    { t: 900, kind: "server_step", codexSmoothPct: 0, codexServerPct: 0, codexCredits: 500, codexAnchorTs: 900, codexCreditsTs: 900 },
    { t: 1010, kind: "server_step", codexSmoothPct: 0, codexServerPct: 0, codexCredits: 0, codexAnchorTs: 1010, codexCreditsTs: 1010 },
    { t: 4520, kind: "server_step", codexSmoothPct: 0, codexServerPct: 0, codexCredits: 0, codexAnchorTs: 4520, codexCreditsTs: 4520 },
  ];
  for (const withAuthoritative of [false, true]) {
    for (const viewMode of ["buckets", "overlay"]) {
      for (const axisMode of ["unified", "reset_align", "reset_split"]) {
        const r2801Svg = renderToStaticMarkup(
          createElement(QuotaChart, {
            series: r2801Series,
            historyCodexStateRev: 4,
            ...(withAuthoritative ? { historyCodexCreditsMode: true, historyCodexCredits: 0 } : {}),
            viewMode,
            axisMode,
            density: "std",
            autoZoom: false,
            show5h: false,
            rangeFrom: 700,
            rangeTo: 4600,
            nowUnix: 4520,
            lang: "en",
            pools: {
              codex: {
                name: "Codex",
                remPct: 0,
                serverRemInt: 0,
                lastAnchorTs: 1010,
                stateRev: 3,
                ratePctPerH: 0,
                resetUnix: 605500,
                credits: 0,
                creditsMode: true,
              },
              gemini: { ...emptyPool, name: "Gemini" },
              claude: { ...emptyPool, name: "Claude" },
            },
          })
        );
        assert.ok(
          r2801Svg.includes("cr</text>"),
          `R28-01 (auth=${withAuthoritative}) ${viewMode}/${axisMode} final deduction 3510s ago must stay on cr axis`
        );
      }
    }
  }
  // Once final deduction ages past 1h (nowUnix=4620 > 1010+3600), 0cr exits credits axis cleanly
  const r2801ExpiredSvg = renderToStaticMarkup(
    createElement(QuotaChart, {
      series: r2801Series,
      historyCodexStateRev: 4,
      viewMode: "buckets",
      axisMode: "unified",
      density: "std",
      autoZoom: false,
      show5h: false,
      rangeFrom: 700,
      rangeTo: 4700,
      nowUnix: 4620,
      lang: "en",
      pools: {
        codex: {
          name: "Codex",
          remPct: 0,
          serverRemInt: 0,
          lastAnchorTs: 1010,
          stateRev: 3,
          ratePctPerH: 0,
          resetUnix: 605500,
          credits: 0,
          creditsMode: false,
        },
        gemini: { ...emptyPool, name: "Gemini" },
        claude: { ...emptyPool, name: "Claude" },
      },
    })
  );
  assert.ok(!r2801ExpiredSvg.includes("cr</text>"), "R28-01 once 0cr deduction ages past 1h, fallback must exit cr axis");

  // R28-02: debit-only history advancement after >75m offline gap preserves polyline break WITHOUT oscillating off cr axis
  const r2802Series = [
    { t: 800, kind: "server_step", codexSmoothPct: 4, codexServerPct: 4, codexCredits: 500, codexAnchorTs: 800, codexCreditsTs: 800 },
    { t: 900, kind: "server_step", codexSmoothPct: 0, codexServerPct: 0, codexCredits: 500, codexAnchorTs: 900, codexCreditsTs: 900 },
    { t: 5500, kind: "debit", codexSmoothPct: 0, codexServerPct: 0, codexAnchorTs: 900 },
  ];
  for (const withAuthoritative of [false, true]) {
    for (const viewMode of ["buckets", "overlay"]) {
      const r2802Svg = renderToStaticMarkup(
        createElement(QuotaChart, {
          series: r2802Series,
          historyCodexStateRev: 3,
          ...(withAuthoritative ? { historyCodexCreditsMode: true, historyCodexCredits: 500 } : {}),
          viewMode,
          axisMode: "unified",
          density: "std",
          autoZoom: false,
          show5h: false,
          rangeFrom: 1900,
          rangeTo: 5500,
          nowUnix: 5500,
          lang: "en",
          pools: {
            codex: {
              name: "Codex",
              remPct: 0,
              serverRemInt: 0,
              lastAnchorTs: 900,
              stateRev: 2,
              ratePctPerH: 0,
              resetUnix: 605500,
              credits: 500,
              creditsMode: true,
            },
            gemini: { ...emptyPool, name: "Gemini" },
            claude: { ...emptyPool, name: "Claude" },
          },
        })
      );
      assert.ok(
        r2802Svg.includes("cr</text>"),
        `R28-02 (auth=${withAuthoritative}) ${viewMode} debit-only rev advance after 4600s offline gap must stay on cr axis`
      );
      assert.ok(
        !/<path[^>]*stroke="#F59E0B"[^>]*stroke-width="2\.2"/.test(r2802Svg),
        `R28-02 (auth=${withAuthoritative}) ${viewMode} must still preserve the >75m offline polyline break (no fabricated bridge line)`
      );
    }
  }

  // P2-2: sliceCreditsForWindow must NOT mutate input cached point when nowUnix === last.t
  const cachedInput = [{ t: 1200, v: 490 }];
  const liveSlice = sliceCreditsForWindow(cachedInput, 1000, 1500, 1200, 480);
  assert.deepEqual(liveSlice, [{ t: 1200, v: 480 }]);
  assert.equal(cachedInput[0].v, 490, "input cached historical point must remain immutable");

  // P2-3: sub-0.1cr balances keep two decimal places for tooltip precision
  assert.equal(fmtCreditsNumber(0.04), "0.04");
  assert.equal(fmtCreditsHero(0.04), "0.04cr");
});

test("Round-30 frontend fixes: daemonGen reset, material-only refresh sig, legacy staircase, NaN/unsorted safety, alias resolver, outage & wider-window endpoint", async (t) => {
  const server = await createServer({
    root: fileURLToPath(new URL("../", import.meta.url)),
    configFile: false,
    server: { middlewareMode: true, hmr: false, ws: false, watch: null },
    optimizeDeps: { noDiscovery: true },
  });
  t.after(() => server.close());

  const { createCoalescedHistoryLoader, buildCodexMaterialSig } = await server.ssrLoadModule(
    "/src/components/DashboardWindow.tsx"
  );
  const { QuotaChart, aggregatePoolBuckets, sliceForWindow } = await server.ssrLoadModule(
    "/src/components/QuotaChart.tsx"
  );
  const { createModelAliasResolver, resolveModelAlias } = await server.ssrLoadModule(
    "/src/modelAliases.ts"
  );
  const { latestCodexAnchorTs, chronological } = await server.ssrLoadModule("/src/chartSeries.ts");

  // R29-02: createCoalescedHistoryLoader unpins when daemonGen changes across crash/restart even if codexStateRev drops
  const committed = [];
  let responseIdx = 0;
  const responses = [
    { t: 1100, hours: 168, daemonGen: 1001, codexStateRev: 2, codexCreditsMode: true, codexCredits: 500, series: [], recentDebits: [] },
    { t: 1150, hours: 168, daemonGen: 1001, codexStateRev: 1, codexCreditsMode: false, codexCredits: 500, series: [], recentDebits: [] }, // stale same-gen: must reject
    { t: 1200, hours: 168, daemonGen: 2002, codexStateRev: 1, codexCreditsMode: false, codexCredits: 500, series: [], recentDebits: [] }, // restarted daemon new gen: must accept
  ];
  const loader = createCoalescedHistoryLoader(
    async () => responses[responseIdx++],
    (b) => committed.push(b)
  );
  await loader(168);
  await loader(168);
  await loader(168);
  assert.equal(committed.length, 2, "same-gen lower rev must be rejected while new-gen lower rev must commit");
  assert.equal(committed[0].daemonGen, 1001);
  assert.equal(committed[1].daemonGen, 2002);
  assert.equal(committed[1].codexStateRev, 1);

  // H1: buildCodexMaterialSig ignores timestamp-only lastAnchorTs advances while tracking balance/credits/mode/reset/gen
  const basePool = {
    id: "codex-gpt",
    label: "GPT",
    shortTag: "GPT",
    bgBase: "",
    bgFill: "",
    edgeColor: "",
    accent: "",
    remPct: 75,
    lastAnchorTs: 1000,
    lastAnchorRemPct: 75,
    credits: 500,
    creditsMode: false,
    resetTime: "2027-01-01T00:00:00Z",
    sparkline: [],
  };
  assert.equal(
    buildCodexMaterialSig(10, basePool),
    buildCodexMaterialSig(10, { ...basePool, lastAnchorTs: 1001 }),
    "timestamp-only anchor updates must produce identical material signature"
  );
  assert.notEqual(
    buildCodexMaterialSig(10, basePool),
    buildCodexMaterialSig(10, { ...basePool, credits: 499 }),
    "credit deduction must change material signature"
  );
  assert.notEqual(
    buildCodexMaterialSig(10, basePool),
    buildCodexMaterialSig(11, basePool),
    "daemonGen change must change material signature"
  );

  // R30-04: legacy staircase without codexAnchorTs continues scanning back past 10s
  const legacySeries = [
    { t: 10, kind: "server_step", codexServerPct: 80 },
    { t: 30, kind: "codex_debit", codexServerPct: 80 },
  ];
  assert.deepEqual(
    buildCodexStepPoints(legacySeries, 35, 100, 100, 90, 5),
    [{ t: 35, v: 80 }, { t: 100, v: 80 }],
    "stale live anchor at t=5 must NOT override official legacy observation at t=10"
  );

  // R30-05: aggregatePoolBuckets deterministic family ordering with integer-like aliases & zero-width window
  const aliasEvents = [
    { t: 60, pool: "codex", model: "a", shortName: "a", bp: 10, dur: 5 },
    { t: 60, pool: "codex", model: "b", shortName: "b", bp: 10, dur: 5 },
  ];
  const agg = aggregatePoolBuckets(aliasEvents, "codex", 0, 120, 60, { a: "Z", b: "2" });
  assert.deepEqual(agg.families, ["2", "Z"], "equal-count families must sort deterministically");
  const zeroWin = aggregatePoolBuckets(aliasEvents, "codex", 60, 60, 60, { a: "Z", b: "2" });
  assert.equal(zeroWin.totalCalls, 0, "zero-width viewport must report 0 calls");
  assert.deepEqual(zeroWin.buckets, []);

  // H5: createModelAliasResolver matches resolveModelAlias across exact & longest-substring rules
  const aliases = { "gpt-6.3-astra": "A6", astra: "AS", "carbon-medium": "CM", carbon: "C" };
  const compiled = createModelAliasResolver(aliases);
  for (const [m, s, fb] of [
    ["gpt-6.3-astra", "63A", "GPT-6.3"],
    ["gemini-4-carbon-medium", "4C", "Carbon"],
    ["gemini-4-carbon-high", "4C", "Carbon"],
    ["unknown-model", "UNK", "Other"],
  ]) {
    assert.equal(compiled(m, s, fb), resolveModelAlias(m, s, aliases, fb));
  }

  // R30-06: non-finite timestamps filtered cleanly & unsorted points handled safely in sliceForWindow
  const nanSeries = [
    { t: 10, kind: "server_step", codexServerPct: 80, codexAnchorTs: 10 },
    { t: Number.NaN, kind: "server_step", codexServerPct: 70, codexAnchorTs: 15 },
    { t: 20, kind: "server_step", codexServerPct: 60, codexAnchorTs: 20 },
  ];
  assert.equal(chronological(nanSeries).length, 2);
  assert.equal(latestCodexAnchorTs(nanSeries, 22), 20);
  const unsorted5h = sliceForWindow(
    [{ t: 10, v: 1 }, { t: 30, v: 3 }, { t: 20, v: 2 }],
    10,
    25,
    40,
    null
  );
  assert.deepEqual(unsorted5h, [{ t: 10, v: 1 }, { t: 20, v: 2 }]);

  // R30-07 & R29-P2-01: unavailable live snapshot & equal-rev omitted live creditsMode preserve cr axis
  const emptyPool = { remPct: null, ratePctPerH: 0, resetUnix: null };
  const r2801Series = [
    { t: 800, kind: "server_step", codexSmoothPct: 4, codexServerPct: 4, codexCredits: 500, codexAnchorTs: 800, codexCreditsTs: 800 },
    { t: 900, kind: "server_step", codexSmoothPct: 0, codexServerPct: 0, codexCredits: 500, codexAnchorTs: 900, codexCreditsTs: 900 },
    { t: 1010, kind: "server_step", codexSmoothPct: 0, codexServerPct: 0, codexCredits: 0, codexAnchorTs: 1010, codexCreditsTs: 1010 },
    { t: 4520, kind: "server_step", codexSmoothPct: 0, codexServerPct: 0, codexCredits: 0, codexAnchorTs: 4520, codexCreditsTs: 4520 },
  ];
  // R30-07: empty timeout live pool (all fields null / creditsMode undefined) preserves authoritative cr axis
  const outageSvg = renderToStaticMarkup(
    createElement(QuotaChart, {
      series: r2801Series,
      historyCodexStateRev: 4,
      historyCodexCreditsMode: true,
      historyCodexCredits: 500,
      viewMode: "buckets",
      axisMode: "unified",
      density: "std",
      autoZoom: false,
      show5h: false,
      rangeFrom: 700,
      rangeTo: 4600,
      nowUnix: 4520,
      lang: "en",
      pools: {
        codex: { name: "Codex", remPct: null, lastAnchorTs: null, stateRev: null, ratePctPerH: 0, resetUnix: null, credits: null, creditsMode: undefined },
        gemini: { ...emptyPool, name: "Gemini" },
        claude: { ...emptyPool, name: "Claude" },
      },
    })
  );
  assert.ok(outageSvg.includes("cr</text>"), "R30-07 empty live timeout snapshot must preserve authoritative cr axis");

  // R29-P2-01: liveRev == histRev with omitted optional live creditsMode preserves authoritative cr axis
  const eqRevOmittedSvg = renderToStaticMarkup(
    createElement(QuotaChart, {
      series: r2801Series,
      historyCodexStateRev: 4,
      historyCodexCreditsMode: true,
      historyCodexCredits: 0,
      viewMode: "buckets",
      axisMode: "unified",
      density: "std",
      autoZoom: false,
      show5h: false,
      rangeFrom: 700,
      rangeTo: 4600,
      nowUnix: 4520,
      lang: "en",
      pools: {
        codex: { name: "Codex", remPct: 0, lastAnchorTs: 4520, stateRev: 4, ratePctPerH: 0, resetUnix: 605500, credits: 0 },
        gemini: { ...emptyPool, name: "Gemini" },
        claude: { ...emptyPool, name: "Claude" },
      },
    })
  );
  assert.ok(eqRevOmittedSvg.includes("cr</text>"), "R29-P2-01 equal rev with omitted live creditsMode must use authoritative history mode");

  // R29-P2-02: subsecond history deduction (t=1200.8 -> 0cr) scales axis immediately at whole-second nowUnix=1200
  const subsecSvg = renderToStaticMarkup(
    createElement(QuotaChart, {
      series: [
        { t: 1000, kind: "server_step", codexSmoothPct: 0, codexServerPct: 0, codexCredits: 500, codexAnchorTs: 1000, codexCreditsTs: 1000 },
        { t: 1200.8, kind: "server_step", codexSmoothPct: 0, codexServerPct: 0, codexCredits: 0, codexAnchorTs: 1200.8, codexCreditsTs: 1200.8 },
      ],
      historyCodexStateRev: 2,
      historyCodexCreditsMode: true,
      historyCodexCredits: 0,
      viewMode: "buckets",
      axisMode: "unified",
      density: "std",
      autoZoom: true,
      show5h: false,
      rangeFrom: 900,
      rangeTo: 1300,
      nowUnix: 1200,
      lang: "en",
      pools: {
        codex: { name: "Codex", remPct: 0, lastAnchorTs: 1000, stateRev: 1, ratePctPerH: 0, resetUnix: 605500, credits: 500, creditsMode: true },
        gemini: { ...emptyPool, name: "Gemini" },
        claude: { ...emptyPool, name: "Claude" },
      },
    })
  );
  assert.ok(subsecSvg.includes(">0.0cr</text>"), "R29-P2-02 subsecond 0cr deduction at 1200.8 must scale Y-axis to include 0.0cr at nowUnix=1200");
  assert.ok(!subsecSvg.includes(">475cr</text>"), "R29-P2-02 must NOT stay scaled around 475-525cr");

  // R29-P2-03: wider viewport [500, 5500] with 4600s offline gap renders isolated endpoint dot at nowUnix=5500
  const widerGapSeries = [
    { t: 900, kind: "server_step", codexSmoothPct: 0, codexServerPct: 0, codexCredits: 500, codexAnchorTs: 900, codexCreditsTs: 900 },
    { t: 5500, kind: "debit", codexSmoothPct: 0, codexServerPct: 0, codexAnchorTs: 900 },
  ];
  for (const viewMode of ["buckets", "overlay"]) {
    const widerSvg = renderToStaticMarkup(
      createElement(QuotaChart, {
        series: widerGapSeries,
        historyCodexStateRev: 3,
        historyCodexCreditsMode: true,
        historyCodexCredits: 500,
        viewMode,
        axisMode: "unified",
        density: "std",
        autoZoom: false,
        show5h: false,
        rangeFrom: 500,
        rangeTo: 5500,
        nowUnix: 5500,
        lang: "en",
        pools: {
          codex: { name: "Codex", remPct: 0, lastAnchorTs: 900, stateRev: 2, ratePctPerH: 0, resetUnix: 605500, credits: 500, creditsMode: true },
          gemini: { ...emptyPool, name: "Gemini" },
          claude: { ...emptyPool, name: "Claude" },
        },
      })
    );
    const dotMatches = widerSvg.match(/<circle[^>]*r="3"[^>]*fill="#F59E0B"/g) ?? [];
    assert.equal(
      dotMatches.length,
      2,
      `R29-P2-03 wider viewport (${viewMode}) must keep historical dot @ 900 AND render isolated endpoint dot @ 5500 (found ${dotMatches.length})`
    );
    assert.ok(
      !/<path[^>]*stroke="#F59E0B"[^>]*stroke-width="2\.2"/.test(widerSvg),
      `R29-P2-03 wider viewport (${viewMode}) must NOT bridge the 4600s offline gap`
    );
  }
});

test("Configurable paceWindowSec & rateSustained drive KPI badge (<1h in minutes), endurance, and chart forecast", async (t) => {
  const server = await createServer({
    root: fileURLToPath(new URL("../", import.meta.url)),
    configFile: false,
    server: { middlewareMode: true, hmr: false, ws: false, watch: null },
    optimizeDeps: { noDiscovery: true },
  });
  t.after(() => server.close());
  const { DashboardWindow } = await server.ssrLoadModule("/src/components/DashboardWindow.tsx");
  const { FlyoutPanel } = await server.ssrLoadModule("/src/components/FlyoutPanel.tsx");

  const snap = {
    source: "live_mem",
    paceWindowSec: 300,
    fetchedAtMs: 1_000_000,
    accounts: [
      {
        id: "openai",
        name: "OpenAI Pro",
        activeCount: 24,
        calls1h: 120,
        calls6h: 200,
        pools: [
          {
            id: "codex-gpt",
            label: "GPT (Codex)",
            shortTag: "GPT",
            bgBase: "#1E304F",
            bgFill: "#254D8A",
            edgeColor: "#60A5FA",
            accent: "#3B82F6",
            remPct: 50.0,
            rateLive: 100.0,
            rateSustained: 100.0,
            rate1h: 12.0,
            rate6h: 2.5,
            etaExhaustHours: 0.5,
            paceRatio: 200.0,
            hoursUntilReset: 100,
            inFlight: true,
            sparkline: [],
          },
        ],
      },
    ],
    activeFlights: [],
    peers: [],
  };
  const cfg = {
    mode: "detailed",
    placement: "right",
    refreshSec: 1,
    material: "solid",
    peerSyncMode: "low_bw",
    lang: "en",
    openaiName: "OpenAI Pro",
    googleName: "Google Ultra",
  };
  const dashHtml = renderToStaticMarkup(
    createElement(DashboardWindow, {
      snapshot: snap,
      config: cfg,
      onRefresh: async () => {},
      onUpdateConfig: () => {},
    })
  );
  assert.ok(dashHtml.includes("30m"), "KPI badge & endurance must show 30m for 0.5h ETA instead of lagging 6h 20h ETA");
  assert.ok(!dashHtml.includes("· 0h"), "sub-1h ETA badge must render minutes, never 0h");

  const flyHtml = renderToStaticMarkup(
    createElement(FlyoutPanel, {
      snapshot: snap,
      config: cfg,
      onRefresh: async () => {},
      onOpenDashboard: () => {},
      onUpdateConfig: () => {},
      onHide: () => {},
    })
  );
  assert.ok(flyHtml.includes("~30m"), "Flyout sub-1h pace badge must format in minutes");
});

test("Round-31 frontend fixes: Overlay % forecasts, reserved __proto__ alias parity, same-gen cross-window monotonicity, subsecond credits endpoint", async (t) => {
  const server = await createServer({
    root: fileURLToPath(new URL("../", import.meta.url)),
    configFile: false,
    server: { middlewareMode: true, hmr: false, ws: false, watch: null },
    optimizeDeps: { noDiscovery: true },
  });
  t.after(() => server.close());
  const { QuotaChart, aggregatePoolBuckets } = await server.ssrLoadModule(
    "/src/components/QuotaChart.tsx"
  );
  const { createCoalescedHistoryLoader } = await server.ssrLoadModule(
    "/src/components/DashboardWindow.tsx"
  );

  // R31-08: Overlay mode renders percentage forecast dashed paths for all 3 active percentage pools
  const ovSvg = renderToStaticMarkup(
    createElement(QuotaChart, {
      series: [
        { t: 1000, kind: "server_step", codexSmoothPct: 80, codexServerPct: 80, geminiWeeklyPct: 70, claudeWeeklyPct: 60 },
        { t: 1100, kind: "server_step", codexSmoothPct: 78, codexServerPct: 78, geminiWeeklyPct: 69, claudeWeeklyPct: 58 },
      ],
      viewMode: "overlay",
      axisMode: "unified",
      density: "std",
      autoZoom: false,
      show5h: false,
      rangeFrom: 900,
      rangeTo: 5000,
      nowUnix: 1200,
      lang: "en",
      pools: {
        codex: { name: "Codex", remPct: 78, ratePctPerH: 10, prediction: { rate: 10, trend: 1 }, resetUnix: 100000, creditsMode: false },
        gemini: { name: "Gemini", remPct: 69, ratePctPerH: 8, prediction: { rate: 8, trend: 1 }, resetUnix: 100000 },
        claude: { name: "Claude", remPct: 58, ratePctPerH: 6, prediction: { rate: 6, trend: 1 }, resetUnix: 100000 },
      },
    })
  );
  const ovForecasts = ovSvg.match(/stroke-dasharray="7 4"/g) ?? [];
  assert.equal((ovSvg.match(/data-forecast="window"/g) ?? []).length, 3);
  assert.equal(ovForecasts.length, 3, `Overlay mode must render all 3 percentage forecasts (found ${ovForecasts.length})`);

  // R31-14: Reserved Object.prototype property names like "__proto__" produce valid buckets & families
  const protoEvents = [
    { t: 60, pool: "codex", model: "a", shortName: "a", bp: 10, dur: 5 },
  ];
  const protoAgg = aggregatePoolBuckets(protoEvents, "codex", 0, 120, 60, { a: "__proto__" });
  assert.deepEqual(protoAgg.families, ["__proto__"]);
  assert.equal(protoAgg.buckets[0].callsByFam["__proto__"], 1);
  // Confirm QuotaChart indexed path renders cleanly with "__proto__" alias too
  const protoSvg = renderToStaticMarkup(
    createElement(QuotaChart, {
      series: [{ t: 60, kind: "server_step", codexSmoothPct: 80, codexServerPct: 80 }],
      bucketEvents: protoEvents,
      modelAliases: { a: "__proto__" },
      viewMode: "buckets",
      axisMode: "unified",
      density: "std",
      autoZoom: false,
      show5h: false,
      rangeFrom: 0,
      rangeTo: 300,
      nowUnix: 120,
      lang: "en",
      pools: {
        codex: { name: "Codex", remPct: 80, ratePctPerH: 0, resetUnix: 100000, creditsMode: false },
        gemini: { name: "Gemini", remPct: null, ratePctPerH: 0, resetUnix: null },
        claude: { name: "Claude", remPct: null, ratePctPerH: 0, resetUnix: null },
      },
    })
  );
  assert.ok(protoSvg.includes("__proto__"), "indexed bucket path must preserve __proto__ alias family");

  // R31-15: Same-generation revision protection holds even when history window hours changes
  const commits = [];
  let idx = 0;
  const seq = [
    { t: 1000, hours: 168, daemonGen: 2, codexStateRev: 5, series: [], recentDebits: [] },
    { t: 1010, hours: 0, daemonGen: 2, codexStateRev: 4, series: [], recentDebits: [] }, // stale same-gen on new window -> reject
    { t: 1020, hours: 0, daemonGen: 2, codexStateRev: 5, series: [], recentDebits: [] }, // fresh same-gen on new window -> commit
    { t: 1030, hours: 168, daemonGen: 3, codexStateRev: 1, series: [], recentDebits: [] }, // new daemonGen -> commit
  ];
  const loader = createCoalescedHistoryLoader(
    async () => seq[idx++],
    (b) => commits.push(b)
  );
  await loader(168);
  await loader(0);
  await loader(0);
  await loader(168);
  assert.deepEqual(
    commits.map((b) => [b.daemonGen, b.hours, b.codexStateRev]),
    [[2, 168, 5], [2, 0, 5], [3, 168, 1]],
    "R31-15 must reject lower rev within same daemonGen across window changes while accepting equal/higher rev or new daemonGen"
  );

  // R31-10: Subsecond credits deduction (1100: 100cr -> 1200.8: 90cr at nowUnix=1200) updates polyline endpoint (not stuck flat at 100cr)
  const subsecLineSvg = renderToStaticMarkup(
    createElement(QuotaChart, {
      series: [
        { t: 1100, kind: "server_step", codexSmoothPct: 0, codexServerPct: 0, codexCredits: 100, codexAnchorTs: 1100, codexCreditsTs: 1100 },
        { t: 1200.8, kind: "server_step", codexSmoothPct: 0, codexServerPct: 0, codexCredits: 90, codexAnchorTs: 1200.8, codexCreditsTs: 1200.8 },
      ],
      historyCodexStateRev: 2,
      historyCodexCreditsMode: true,
      historyCodexCredits: 90,
      viewMode: "overlay",
      axisMode: "unified",
      density: "std",
      autoZoom: true,
      show5h: false,
      rangeFrom: 1000,
      rangeTo: 1300,
      nowUnix: 1200,
      lang: "en",
      pools: {
        codex: { name: "Codex", remPct: 0, lastAnchorTs: 1100, stateRev: 1, ratePctPerH: 0, resetUnix: 100000, credits: 100, creditsMode: true },
        gemini: { name: "Gemini", remPct: null, ratePctPerH: 0, resetUnix: null },
        claude: { name: "Claude", remPct: null, ratePctPerH: 0, resetUnix: null },
      },
    })
  );
  const crPathD = subsecLineSvg.match(/<path d="([^"]+)" fill="none" stroke="#F59E0B" stroke-width="2\.2"/)?.[1];
  assert.ok(crPathD, "R31-10 overlay credits path must exist");
  const pts = crPathD.split(" ");
  assert.ok(pts.length >= 2, "R31-10 credits path must have >= 2 points");
  const y0 = Number(pts[0].split(",")[1]);
  const yLast = Number(pts[pts.length - 1].split(",")[1]);
  assert.ok(yLast > y0 + 1, `R31-10 credits polyline endpoint must drop to 90cr (yLast=${yLast} > y0=${y0}), not stay flat at 100cr`);
});
