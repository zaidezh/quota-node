import assert from "node:assert/strict";
import test from "node:test";
import {
  acceptMonotonicConfig,
  acceptMonotonicSnapshot,
  cycleVisibleBarMode,
  normalizeTaskbarMode,
  resolveEffectiveTier,
  TASKBAR_VISUAL_TIERS,
  visualTierRank,
} from "../src/taskbarLayout.ts";

test("tray mode never renders a taskbar tier and is unaffected by width compression", () => {
  for (const w of [null, 0, 32, 75, 200, 488, 1920]) {
    assert.equal(resolveEffectiveTier("tray", w), null);
    assert.equal(resolveEffectiveTier("tray", w, "detailed"), null);
  }
});

test("manual max state is a strict upper bound across all widths", () => {
  const widths = [32, 48, 67, 68, 75, 96, 143, 144, 184, 303, 304, 324, 463, 464, 488, 1200];
  for (const maxMode of TASKBAR_VISUAL_TIERS) {
    const maxRank = visualTierRank(maxMode);
    let lastRank = -1;
    for (const w of widths) {
      const resolved = resolveEffectiveTier(maxMode, w);
      assert.ok(resolved !== null);
      const rank = visualTierRank(resolved);
      assert.ok(rank <= maxRank, `mode=${maxMode} width=${w} exceeded ceiling: ${resolved}`);
      assert.ok(rank >= lastRank, `mode=${maxMode} width=${w} was non-monotonic`);
      lastRank = rank;
    }
    // Wide screen reaches exactly the chosen max state
    assert.equal(resolveEffectiveTier(maxMode, 1200), maxMode);
  }
});

test("squeezed taskbar (75px crowded slot) compresses cleanly from detailed to mini", () => {
  assert.equal(resolveEffectiveTier("detailed", 488), "detailed");
  assert.equal(resolveEffectiveTier("detailed", 324), "compact");
  assert.equal(resolveEffectiveTier("detailed", 190), "stacked");
  assert.equal(resolveEffectiveTier("detailed", 75), "mini");
  assert.equal(resolveEffectiveTier("detailed", 48), "icon");
});

test("upgrade hysteresis prevents 1-2px DPI jitter near tier boundaries", () => {
  // Drop from compact to stacked at 303px
  assert.equal(resolveEffectiveTier("detailed", 303, "compact"), "stacked");
  // Slight bounce to 305..311px stays stacked until 304 + 8 = 312px
  assert.equal(resolveEffectiveTier("detailed", 305, "stacked"), "stacked");
  assert.equal(resolveEffectiveTier("detailed", 311, "stacked"), "stacked");
  assert.equal(resolveEffectiveTier("detailed", 312, "stacked"), "compact");
  // Big jump when crowding ends goes straight back to detailed
  assert.equal(resolveEffectiveTier("detailed", 488, "mini"), "detailed");
});

test("cycleVisibleBarMode loops through bar tiers and restores detailed from tray", () => {
  assert.equal(cycleVisibleBarMode("detailed"), "compact");
  assert.equal(cycleVisibleBarMode("compact"), "stacked");
  assert.equal(cycleVisibleBarMode("stacked"), "mini");
  assert.equal(cycleVisibleBarMode("mini"), "icon");
  assert.equal(cycleVisibleBarMode("icon"), "detailed");
  assert.equal(cycleVisibleBarMode("tray"), "detailed");
  assert.equal(normalizeTaskbarMode("unknown"), "detailed");
});

test("acceptMonotonicConfig rejects stale earlier patch response after newer config-updated event", () => {
  const base = {
    mode: "detailed",
    placement: "right",
    refreshSec: 1,
    material: "solid",
    peerSyncMode: "low_bw",
    lang: "zh",
    openaiName: "OpenAI Pro",
    googleName: "Google Ultra",
    rev: 1,
  };
  const newerEvent = { ...base, mode: "tray", lang: "en", rev: 3 };
  const staleResponse = { ...base, mode: "detailed", lang: "en", rev: 2 };

  const afterEvent = acceptMonotonicConfig(base, newerEvent);
  assert.equal(afterEvent.mode, "tray");
  assert.equal(afterEvent.rev, 3);

  // Older IPC response arriving late MUST NOT roll back `tray` to `detailed`
  const afterStale = acceptMonotonicConfig(afterEvent, staleResponse);
  assert.equal(afterStale.mode, "tray");
  assert.equal(afterStale.rev, 3);

  // Newer revision advances normally
  const newest = { ...newerEvent, mode: "mini", rev: 4 };
  assert.equal(acceptMonotonicConfig(afterStale, newest).mode, "mini");
});

test("acceptMonotonicSnapshot rejects stale initial or refresh telemetry responses", () => {
  const mk = (ts) => ({ source: "live_mem", fetchedAtMs: ts, accounts: [], activeFlights: [] });
  assert.equal(acceptMonotonicSnapshot(mk(200), mk(100)).fetchedAtMs, 200);
  assert.equal(acceptMonotonicSnapshot(mk(400), mk(300)).fetchedAtMs, 400);
  assert.equal(acceptMonotonicSnapshot(mk(400), mk(450)).fetchedAtMs, 450);
  assert.equal(acceptMonotonicSnapshot(mk(0), mk(100)).fetchedAtMs, 100);
});
