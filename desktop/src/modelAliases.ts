import type { ModelFlightCount } from "./types";

interface CompiledAliases {
  exact: Map<string, string>;
  // Original order for exact-match tie breaking when different fields match different keys.
  ordered: ReadonlyArray<readonly [string, string]>;
  // Sorted by key length descending so the first substring match is always the longest match.
  substrings: ReadonlyArray<readonly [string, string]>;
}

function compileAliases(aliases: Record<string, string>): CompiledAliases {
  const exact = new Map<string, string>();
  const ordered: Array<readonly [string, string]> = [];
  for (const [k, v] of Object.entries(aliases)) {
    const kt = k.trim().toLowerCase();
    const vt = v.trim();
    if (!kt || !vt) continue;
    if (!exact.has(kt)) exact.set(kt, vt);
    ordered.push([kt, vt] as const);
  }
  const substrings = [...ordered].sort((a, b) => b[0].length - a[0].length);
  return { exact, ordered, substrings };
}

function resolveWithCompiled(
  compiled: CompiledAliases,
  rawModel: string,
  shortName: string,
  fallbackLabel: string
): string {
  if (compiled.substrings.length === 0) return fallbackLabel;

  const rawLow = (rawModel || "").trim().toLowerCase();
  const shortLow = (shortName || "").trim().toLowerCase();
  const fbLow = (fallbackLabel || "").trim().toLowerCase();

  const hitRaw = rawLow ? compiled.exact.get(rawLow) : undefined;
  const hitShort = shortLow ? compiled.exact.get(shortLow) : undefined;
  const hitFb = fbLow ? compiled.exact.get(fbLow) : undefined;
  if (hitRaw !== undefined || hitShort !== undefined || hitFb !== undefined) {
    if (hitRaw !== undefined && (hitShort === undefined || hitShort === hitRaw) && (hitFb === undefined || hitFb === hitRaw)) {
      return hitRaw;
    }
    if (hitShort !== undefined && hitRaw === undefined && (hitFb === undefined || hitFb === hitShort)) {
      return hitShort;
    }
    if (hitFb !== undefined && hitRaw === undefined && hitShort === undefined) {
      return hitFb;
    }
    for (const [k, v] of compiled.ordered) {
      if (k === rawLow || k === shortLow || k === fbLow) return v;
    }
  }

  for (const [k, v] of compiled.substrings) {
    if (rawLow.includes(k) || shortLow.includes(k) || fbLow.includes(k)) {
      return v;
    }
  }
  return fallbackLabel;
}

/**
 * Compile custom model aliases once and return a memoized resolver for bulk event classification.
 * Collapses O(events * aliases) repeated alias normalization into O(unique_models * aliases).
 */
export function createModelAliasResolver(
  aliases?: Record<string, string>
): (rawModel: string, shortName: string, fallbackLabel?: string) => string {
  if (!aliases) {
    return (_rawModel, shortName, fallbackLabel = shortName) => fallbackLabel;
  }
  const compiled = compileAliases(aliases);
  if (compiled.substrings.length === 0) {
    return (_rawModel, shortName, fallbackLabel = shortName) => fallbackLabel;
  }
  const cache = new Map<string, string>();
  return (rawModel: string, shortName: string, fallbackLabel = shortName): string => {
    const key = `${rawModel}\0${shortName}\0${fallbackLabel}`;
    const hit = cache.get(key);
    if (hit !== undefined) return hit;
    const resolved = resolveWithCompiled(compiled, rawModel, shortName, fallbackLabel);
    if (cache.size < 4096) {
      cache.set(key, resolved);
    }
    return resolved;
  };
}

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
  const compiled = compileAliases(aliases);
  return resolveWithCompiled(compiled, rawModel, shortName, fallbackLabel);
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
