import { useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { AppLang, TelemetrySnapshot } from "../types";
import { useI18n } from "../i18n";
import { noticeHint, noticeKind, noticePools, radarPool } from "../telemetryState";
import { isPoolCreditsMode } from "../creditsFormat";

export function ResetBanner({ snapshot, lang }: { snapshot: TelemetrySnapshot; lang: AppLang }) {
  const { t } = useI18n(lang);
  const [pending, setPending] = useState("");
  const [error, setError] = useState("");
  const notice = snapshot.resetRadar?.activeNotices?.[0];
  if (!notice) return null;

  const ids = noticePools(notice);
  const names = { codex: "Codex", gemini: "Gemini" };
  const label = ids.map(id => names[id]).join(" + ") || notice.pool;
  const pools = snapshot.accounts.flatMap(a => a.pools);
  const hints = notice.verifiedLandedAt != null
    ? [noticeHint(notice, null, null, lang)]
    : ids.map(id => {
        const pool = pools.find(p => radarPool(p.id) === id);
        const rem = pool && !isPoolCreditsMode(pool) ? pool.remPct : null;
        const hint = noticeHint(notice, id, rem, lang);
        return hint && ids.length > 1 ? `${names[id]} · ${hint}` : hint;
      }).filter(Boolean);
  const ack = async () => {
    setPending(notice.key);
    setError("");
    try {
      await invoke("ack_reset_radar", { keys: [notice.key], all: false });
    } catch (e) {
      setError(String(e));
    } finally {
      setPending("");
    }
  };

  return (
    <section className="flex flex-wrap shrink-0 items-center gap-x-3 gap-y-1 rounded-md border border-amber-300/25 bg-amber-400/[0.07] px-3 py-1.5 text-[11px]">
      <strong className="text-amber-200">{t[noticeKind(notice.kind)]} · {label}</strong>
      <div className="flex-1 min-w-[150px]">
        <div className="truncate font-medium text-white" title={notice.title}>{notice.title}</div>
        {hints.map(hint => <div key={hint} className="text-amber-100/80">{hint}</div>)}
      </div>
      <div className="ml-auto flex items-center gap-3">
        {notice.sourceUrl && (
          <button className="cursor-pointer text-sky-300 hover:underline"
            onClick={() => invoke("open_external_url", { url: notice.sourceUrl }).catch(e => setError(String(e)))}>
            {t.openSource} ↗
          </button>
        )}
        <button className="cursor-pointer rounded bg-amber-200 px-2 py-1 font-semibold text-slate-950 hover:bg-amber-100 disabled:opacity-50"
          disabled={!notice.key || !!pending} onClick={ack}>{t.markRead}</button>
      </div>
      {error && <span role="alert" className="truncate text-red-300" title={error}>{error}</span>}
    </section>
  );
}
