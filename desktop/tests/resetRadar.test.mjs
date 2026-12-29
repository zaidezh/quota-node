import assert from "node:assert/strict";
import test from "node:test";
import {
  forecastHint, isNoticeVerifiedForPool, noticeHint, noticeKind, noticePools, poolIndicator, radarSummary, visualStyle,
} from "../src/telemetryState.ts";

function marks(notice) {
  const radar = radarSummary({ unreadCodex: 1, unreadGemini: 1, activeNotices: [notice] });
  return ["codex-gpt", "google-gemini"].map(id => poolIndicator(radar, id));
}

test("forecast with verified_landed_at replaces concurrency advice even at timestamp zero", () => {
  const n = { pool: "codex", kind: "forecast", verifiedLandedAt: 0 };
  assert.equal(noticeKind(n.kind), "forecast");
  assert.equal(noticeHint(n, "codex", 75, "zh"), "官方锚点已实测到账");
  assert.equal(marks(n)[0], "✓");
  assert.equal(isNoticeVerifiedForPool(n, "gemini"), false);
});

for (const [kind, mark] of [["banked_credit", "🎁"], ["notice", "ⓘ"]]) {
  test(`${kind} retains its label and never prompts extra usage`, () => {
    const n = { pool: "both", kind };
    assert.equal(noticeKind(kind), kind);
    assert.deepEqual(marks(n), [mark, mark]);
    assert.equal(noticeHint(n, "gemini", 65, "zh"), "");
  });
}

test("both + reset_confirmed applies to both pools", () => {
  const n = { pool: "both", kind: "reset_confirmed" };
  assert.equal(noticeKind(n.kind), n.kind);
  assert.deepEqual(noticePools(n), ["codex", "gemini"]);
  assert.deepEqual(marks(n), ["↻", "↻"]);
  assert.equal(noticeHint(n, "codex", 65, "en"), "");
});

test("both + Codex-only verified_codex_at leaves Gemini unverified and vice versa", () => {
  const n = { pool: "both", kind: "forecast", verifiedCodexAt: 123, verifiedGeminiAt: null };
  assert.deepEqual(marks(n), ["✓", "⚡"]);
  assert.equal(noticeHint(n, "codex", null, "zh"), "官方锚点已实测到账");
  assert.match(noticeHint(n, "gemini", 40, "zh"), /放开并发/);
  assert.deepEqual(marks({ ...n, kind: "reset_confirmed" }), ["✓", "↻"]);
  assert.deepEqual(marks({ ...n, verifiedCodexAt: null, verifiedGeminiAt: 0 }), ["⚡", "✓"]);
  n.verifiedLandedAt = 456;
  assert.equal(isNoticeVerifiedForPool(n, "gemini"), false);
  assert.equal(noticeHint(n, "gemini", 40, "zh"), "官方锚点已实测到账");
});

test("legacy or unknown styles stay classic, text opts in", () => {
  for (const style of [undefined, "card", "invalid"]) assert.equal(visualStyle(style), "card");
  assert.equal(visualStyle("text"), "text");
});

test("older snapshots default to healthy, off and empty", () => {
  assert.deepEqual(radarSummary(), {
    mode: "off", healthy: true, stale: false, unreadCount: 0,
    unreadCodex: 0, unreadGemini: 0, activeNotices: [],
  });
  assert.equal(poolIndicator(undefined, "codex-gpt"), "");
});

test("unread counts gate marks per pool, including shared Google account", () => {
  const radar = radarSummary({ mode: "builtin", unreadGemini: 1, activeNotices: [
    { pool: "codex", kind: "verified" }, { pool: "gemini", kind: "reset" },
  ] });
  assert.equal(poolIndicator(radar, "google-gemini"), "↻");
  assert.equal(poolIndicator(radar, "google-claude"), "");
  assert.equal(poolIndicator(radar, "codex-gpt"), "");
  radar.unreadCodex = 1;
  assert.equal(poolIndicator(radar, "codex-gpt"), "✓");
  radar.activeNotices = [];
  assert.equal(poolIndicator(radar, "codex-gpt"), "⚡");
});

test("synergy uses current rounded remaining quota only on forecasts", () => {
  assert.equal(forecastHint("forecast", 56.9, "zh"), "当前剩 57%，可放开并发用掉");
  assert.match(forecastHint("forecast", 80, "en"), /^80% left/);
  for (const value of [null, NaN, 0, -1, 101]) assert.equal(forecastHint("forecast", value, "zh"), "");
  assert.equal(forecastHint("reset", 45, "zh"), "");
});
