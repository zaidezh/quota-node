import React, { useCallback, useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { getCurrentWebviewWindow } from "@tauri-apps/api/webviewWindow";
import type { TelemetrySnapshot, UserConfig } from "./types";
import { TaskbarStrip } from "./components/TaskbarStrip";
import { FlyoutPanel } from "./components/FlyoutPanel";
import { DashboardWindow } from "./components/DashboardWindow";
import { acceptMonotonicConfig, acceptMonotonicSnapshot } from "./taskbarLayout";

const DEFAULT_CONFIG: UserConfig = {
  mode: "detailed",
  placement: "right",
  refreshSec: 1,
  material: "solid",
  peerSyncMode: "low_bw",
  openaiName: "OpenAI Pro",
  googleName: "Google Ultra",
  claudeName: "",
};

const EMPTY_SNAPSHOT: TelemetrySnapshot = {
  source: "none",
  fetchedAtMs: 0,
  updatedAt: null,
  error: null,
  accounts: [],
  activeFlights: [],
};

export default function App() {
  const params = new URLSearchParams(window.location.search);
  const rawView = params.get("view");
  const view =
    rawView === "flyout"
      ? "flyout"
      : rawView === "dashboard"
        ? "dashboard"
        : "bar";

  const [snapshot, setSnapshot] = useState<TelemetrySnapshot>(EMPTY_SNAPSHOT);
  const [config, setConfig] = useState<UserConfig>(DEFAULT_CONFIG);
  const [configHydrated, setConfigHydrated] = useState(view !== "bar");
  const [flyoutOpen, setFlyoutOpen] = useState(false);

  useEffect(() => {
    let cancelled = false;
    let hydrated = view !== "bar";
    let retryTimer: number | null = null;
    const unsubs: Array<() => void> = [];

    const markHydrated = () => {
      hydrated = true;
      if (retryTimer !== null) {
        window.clearTimeout(retryTimer);
        retryTimer = null;
      }
      setConfigHydrated(true);
    };

    const fetchInitialConfig = (attempt: number) => {
      invoke<UserConfig>("get_config")
        .then((c) => {
          if (cancelled) return;
          setConfig((cur) => acceptMonotonicConfig(cur, c));
          markHydrated();
        })
        .catch(() => {
          if (cancelled || hydrated) return;
          const delayMs = Math.min(1000, 120 * Math.pow(2, Math.min(attempt, 3)));
          retryTimer = window.setTimeout(() => fetchInitialConfig(attempt + 1), delayMs);
        });
    };

    const init = async () => {
      // Register window-scoped event listeners BEFORE initial snapshot fetches so:
      // 1) no concurrent update falls in the subscribe-then-fetch gap;
      // 2) targeted `emit_to` broadcasts strictly honor per-window filtering (never hitting retiring bars).
      const currentWin = getCurrentWebviewWindow();
      const settled = await Promise.allSettled([
        currentWin.listen<TelemetrySnapshot>("telemetry-update", (ev) => {
          setSnapshot((cur) => acceptMonotonicSnapshot(cur, ev.payload));
        }),
        currentWin.listen<UserConfig>("config-updated", (ev) => {
          setConfig((cur) => acceptMonotonicConfig(cur, ev.payload));
          markHydrated();
        }),
        currentWin.listen<boolean>("flyout-state", (ev) => {
          setFlyoutOpen(Boolean(ev.payload));
        }),
        currentWin.listen<string>("material-changed", (ev) => {
          setConfig((prev) => ({
            ...prev,
            material: ev.payload === "acrylic" ? "acrylic" : "solid",
          }));
        }),
      ]);
      const fns = settled.flatMap((r) => (r.status === "fulfilled" ? [r.value] : []));
      if (cancelled) {
        fns.forEach((f) => f());
        return;
      }
      unsubs.push(...fns);

      fetchInitialConfig(0);
      invoke<TelemetrySnapshot>("get_telemetry")
        .then((snap) => {
          if (!cancelled) setSnapshot((cur) => acceptMonotonicSnapshot(cur, snap));
        })
        .catch(() => {});
    };

    void init();

    return () => {
      cancelled = true;
      if (retryTimer !== null) {
        window.clearTimeout(retryTimer);
        retryTimer = null;
      }
      unsubs.forEach((f) => f());
    };
  }, []);

  const handleToggleFlyout = useCallback(() => {
    invoke("toggle_flyout").catch(() => {});
  }, []);

  const handleHideFlyout = useCallback(() => {
    invoke("hide_flyout").catch(() => {});
  }, []);

  const handleOpenDashboard = useCallback(() => {
    invoke("open_dashboard").catch(() => {});
  }, []);

  const handleRefresh = useCallback(async () => {
    const fresh = await invoke<TelemetrySnapshot>("force_refresh");
    setSnapshot((cur) => acceptMonotonicSnapshot(cur, fresh));
  }, []);

  const handleUpdateConfig = useCallback((patch: Partial<UserConfig>) => {
    setConfig((prev) => ({ ...prev, ...patch }));
    invoke<UserConfig>("patch_config", { patch })
      .then((saved) => setConfig((cur) => acceptMonotonicConfig(cur, saved)))
      .catch(() => {});
  }, []);

  if (view === "dashboard") {
    return (
      <DashboardWindow
        snapshot={snapshot}
        config={config}
        onRefresh={handleRefresh}
        onUpdateConfig={handleUpdateConfig}
      />
    );
  }

  if (view === "flyout") {
    return (
      <FlyoutPanel
        snapshot={snapshot}
        config={config}
        onRefresh={handleRefresh}
        onOpenDashboard={handleOpenDashboard}
        onUpdateConfig={handleUpdateConfig}
        onHide={handleHideFlyout}
      />
    );
  }

  if (!configHydrated) {
    return null;
  }

  return (
    <TaskbarStrip
      snapshot={snapshot}
      config={config}
      flyoutOpen={flyoutOpen}
      onToggleFlyout={handleToggleFlyout}
    />
  );
}
