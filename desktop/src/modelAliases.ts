import type { ModelFlightCount } from "./types";

/**
 * Resolve user-configured custom model aliases (`config.modelAliases`) on top of
 * built-in short/family names.
 *
 * Matching precedence (case-insensitive):
 * 1. Exact match on raw model ID, short name or display label
 * 2. Longest substring match (e.g. `carbon=C` matches `gemini-4-carbon-medium`)
 */
export function resolveModelAlias(
  rawModel: string,
  shortName: string,
  aliases?: Record<string, string>,
  fallbackLabel = shortName
): string {
  if (!aliases) return fallbackLabel;
  const entries = Object.entries(aliases)
    .map(([k, v]) => [k.trim().toLowerCase(), v.trim()] as const)
    .filter(([k, v]) => k.length > 0 && v.length > 0);
  if (entries.length === 0) return fallbackLabel;

  const rawLow = (rawModel || "").trim().toLowerCase();
  const shortLow = (shortName || "").trim().toLowerCase();
  const fbLow = (fallbackLabel || "").trim().toLowerCase();

  for (const [k, v] of entries) {
    if (k === rawLow || k === shortLow || k === fbLow) return v;
  }

  let bestLen = 0;
  let bestVal: string | null = null;
  for (const [k, v] of entries) {
    if (k.length > bestLen && (rawLow.includes(k) || shortLow.includes(k) || fbLow.includes(k))) {
      bestLen = k.length;
      bestVal = v;
    }
  }
  return bestVal ?? fallbackLabel;
}

export function mergeModelCounts(models: ModelFlightCount[], aliases?: Record<string, string>) {
  const counts = new Map<string, number>();
  for (const m of models) {
    const label = resolveModelAlias(m.model, m.shortName, aliases);
    counts.set(label, (counts.get(label) ?? 0) + m.count);
  }
  return Array.from(counts, ([label, count]) => ({ label, count }))
    .sort((a, b) => b.count - a.count || a.label.localeCompare(b.label));
}

export function formatModelAliasesText(aliases?: Record<string, string>): string {
  if (!aliases) return "";
  return Object.entries(aliases)
    .filter(([k, v]) => k.trim() && v.trim())
    .map(([k, v]) => `${k.trim()}=${v.trim()}`)
    .join(", ");
}

export function parseModelAliasesText(text: string): Record<string, string> {
  const out: Record<string, string> = {};
  for (const part of text.split(/[,;\n\r]+/)) {
    const idx = part.indexOf("=");
    if (idx <= 0) continue;
    const key = part.slice(0, idx).trim();
    const val = part.slice(idx + 1).trim();
    if (key && val) {
      out[key] = val;
    }
  }
  return out;
}
