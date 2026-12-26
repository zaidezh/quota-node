import type {
  TaskbarMaxMode,
  TaskbarVisualTier,
  TelemetrySnapshot,
  UserConfig,
} from "./types";

export const TASKBAR_VISUAL_TIERS: readonly TaskbarVisualTier[] = [
  "icon",
  "mini",
  "stacked",
  "compact",
  "detailed",
];

export const TASKBAR_MAX_MODES: readonly TaskbarMaxMode[] = [
  "detailed",
  "compact",
  "stacked",
  "mini",
  "icon",
  "tray",
];

/** Minimum logical CSS width (px) to render each taskbar tier cleanly without clipping. */
export const TIER_MIN_WIDTH_PX: Record<TaskbarVisualTier, number> = {
  icon: 0,
  mini: 68,
  stacked: 144,
  compact: 304,
  detailed: 464,
};

/** Upgrade hysteresis (px) prevents 1–2px DPI boundary flicker when taskbar buttons shift. */
export const TIER_UPGRADE_HYSTERESIS_PX = 8;

export function normalizeTaskbarMode(raw: string | null | undefined): TaskbarMaxMode {
  switch (raw) {
    case "detailed":
    case "compact":
    case "stacked":
    case "mini":
    case "icon":
    case "tray":
      return raw;
    default:
      return "detailed";
  }
}

export function visualTierRank(tier: TaskbarVisualTier): number {
  return TASKBAR_VISUAL_TIERS.indexOf(tier);
}

export function maxModeToVisualTier(mode: TaskbarMaxMode): TaskbarVisualTier | null {
  if (mode === "tray") return null;
  return mode;
}

/**
 * Resolves the effective rendered taskbar tier given:
 * 1. The user's manually selected maximum state (`maxMode`), which acts as a strict upper bound;
 * 2. The actual host slot width (`measuredWidthPx`), which monotonically compresses the widget
 *    when the Windows taskbar gets crowded (`detailed -> compact -> stacked -> mini -> icon`);
 * 3. Optional `previousTier` to apply upgrade hysteresis against boundary jitter.
 *
 * Returns `null` for `"tray"` mode (DeskBand unmounted; never compressed).
 */
export function resolveEffectiveTier(
  maxMode: TaskbarMaxMode,
  measuredWidthPx: number | null | undefined,
  previousTier: TaskbarVisualTier | null = null
): TaskbarVisualTier | null {
  const maxTier = maxModeToVisualTier(normalizeTaskbarMode(maxMode));
  if (!maxTier) return null;

  const maxRank = visualTierRank(maxTier);
  if (
    measuredWidthPx === null ||
    measuredWidthPx === undefined ||
    !Number.isFinite(measuredWidthPx) ||
    measuredWidthPx <= 0
  ) {
    return maxTier;
  }

  const prevRank = previousTier ? Math.min(visualTierRank(previousTier), maxRank) : null;
  let chosenRank = 0;

  for (let r = 0; r <= maxRank; r++) {
    const tier = TASKBAR_VISUAL_TIERS[r];
    const baseMin = TIER_MIN_WIDTH_PX[tier];
    const threshold =
      prevRank !== null && r > prevRank ? baseMin + TIER_UPGRADE_HYSTERESIS_PX : baseMin;
    if (measuredWidthPx >= threshold) {
      chosenRank = r;
    }
  }

  return TASKBAR_VISUAL_TIERS[chosenRank];
}

/** Cycles visible taskbar sizes for the quick top-bar pill (never accidentally hides to tray). */
export function cycleVisibleBarMode(current: TaskbarMaxMode): TaskbarVisualTier {
  const order: readonly TaskbarVisualTier[] = [
    "detailed",
    "compact",
    "stacked",
    "mini",
    "icon",
  ];
  const idx = order.indexOf(current as TaskbarVisualTier);
  if (idx < 0) return "detailed";
  return order[(idx + 1) % order.length];
}

/**
 * Monotonic config merge guard: prevents an older in-flight IPC command response
 * from overwriting a newer `config-updated` broadcast event.
 */
export function acceptMonotonicConfig(
  current: UserConfig,
  incoming: UserConfig
): UserConfig {
  const curRev = typeof current.rev === "number" ? current.rev : -1;
  const incRev = typeof incoming.rev === "number" ? incoming.rev : -1;
  if (curRev >= 0 && incRev >= 0 && incRev < curRev) {
    return current;
  }
  return incoming;
}

/**
 * Monotonic telemetry merge guard: prevents an older initial `get_telemetry` or `force_refresh`
 * response from overwriting a newer `telemetry-update` broadcast.
 */
export function acceptMonotonicSnapshot(
  current: TelemetrySnapshot,
  incoming: TelemetrySnapshot
): TelemetrySnapshot {
  const curTs = typeof current.fetchedAtMs === "number" ? current.fetchedAtMs : 0;
  const incTs = typeof incoming.fetchedAtMs === "number" ? incoming.fetchedAtMs : 0;
  if (curTs > 0 && incTs > 0 && incTs < curTs) {
    return current;
  }
  return incoming;
}
