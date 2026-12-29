import type {
  AppLang, NodeTelemetryPayload, NoticeKind, RadarPool, ResetNoticeItem, ResetRadarSummary, TaskbarVisualStyle,
} from "./types";

type TelemetryState = {
  data: NodeTelemetryPayload | null;
  pollError: string | null;
};

export function updateTelemetry(
  state: TelemetryState,
  result: { data: NodeTelemetryPayload } | { pollError: string },
): TelemetryState {
  // MeshTransferPage owns the New Link draft. Keep it mounted while offline.
  return "data" in result
    ? { data: result.data, pollError: null }
    : { ...state, pollError: result.pollError };
}

export function visualStyle(value?: string): TaskbarVisualStyle {
  return value === "text" ? "text" : "card";
}

export function radarSummary(value?: Partial<ResetRadarSummary>): ResetRadarSummary {
  return {
    mode: "off", healthy: true, stale: false,
    unreadCount: 0, unreadCodex: 0, unreadGemini: 0, activeNotices: [],
    ...value,
  };
}

export function radarPool(id: string) {
  switch (id.toLowerCase()) {
    case "codex-gpt": case "codex": return "codex";
    case "google-gemini": case "gemini": return "gemini";
    default: return null;
  }
}

export function noticeKind(kind: string): NoticeKind {
  switch (kind) {
    case "forecast": case "reset_confirmed": case "banked_credit": case "notice": return kind;
    case "reset": case "reset_done": case "reset_now": return "reset_confirmed";
    case "card": case "reset_card": case "gift": return "banked_credit";
    default: return "notice";
  }
}

export function noticePools(notice: ResetNoticeItem): RadarPool[] {
  if (notice.pool === "both") return ["codex", "gemini"];
  const pool = radarPool(notice.pool);
  return pool ? [pool] : [];
}

export function isNoticeVerifiedForPool(notice: ResetNoticeItem, pool: RadarPool) {
  const timestamp = pool === "codex" ? notice.verifiedCodexAt : notice.verifiedGeminiAt;
  return timestamp != null || (notice.pool === pool && notice.verifiedLandedAt != null);
}

export function poolIndicator(radar: ResetRadarSummary | undefined, id: string) {
  const pool = radarPool(id);
  if (!pool || !radar || !(pool === "codex" ? radar.unreadCodex > 0 : radar.unreadGemini > 0)) return "";
  const notice = radar.activeNotices.find(n => noticePools(n).includes(pool));
  if (!notice) return "⚡";
  if (isNoticeVerifiedForPool(notice, pool) ||
      ["observed", "verified", "confirmed", "actual"].includes(notice.kind)) return "✓";
  return { forecast: "⚡", reset_confirmed: "↻", banked_credit: "🎁", notice: "ⓘ" }[noticeKind(notice.kind)];
}

export function noticeHint(notice: ResetNoticeItem, pool: RadarPool | null, rem: number | null | undefined, lang: AppLang) {
  if (notice.verifiedLandedAt != null || (pool && isNoticeVerifiedForPool(notice, pool))) {
    return lang === "en" ? "Verified by official anchor" : "官方锚点已实测到账";
  }
  return pool ? forecastHint(notice.kind, rem, lang) : "";
}

export function forecastHint(kind: string, rem: number | null | undefined, lang: AppLang) {
  if (kind !== "forecast" || rem == null || !Number.isFinite(rem) || rem <= 0 || rem > 100) return "";
  const pct = Math.round(rem);
  if (!pct) return "";
  return lang === "en"
    ? `${pct}% left · Increase concurrency before reset`
    : `当前剩 ${pct}%，可放开并发用掉`;
}
