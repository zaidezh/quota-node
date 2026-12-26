import React, { useCallback, useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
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
  const [flyoutOpen, setFlyoutOpen] = useState(false);

  useEffect(() => {
    let cancelled = false;
    const unsubs: Array<() => void> = [];

    const init = async () => {
      // Register event listeners BEFORE initial snapshot fetches so no concurrent update falls in the gap.
      const settled = await Promise.allSettled([
        listen<TelemetrySnapshot>("telemetry-update", (ev) => {
          setSnapshot((cur) => acceptMonotonicSnapshot(cur, ev.payload));
        }),
        listen<UserConfig>("config-updated", (ev) => {
          setConfig((cur) => acceptMonotonicConfig(cur, ev.payload));
        }),
        listen<boolean>("flyout-state", (ev) => {
          setFlyoutOpen(Boolean(ev.payload));
        }),
        listen<string>("material-changed", (ev) => {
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

      invoke<UserConfig>("get_config")
        .then((c) => {
          if (!cancelled) setConfig((cur) => acceptMonotonicConfig(cur, c));
        })
        .catch(() => {});
      invoke<TelemetrySnapshot>("get_telemetry")
        .then((snap) => {
          if (!cancelled) setSnapshot((cur) => acceptMonotonicSnapshot(cur, snap));
        })
        .catch(() => {});
    };

    void init();

    return () => {
      cancelled = true;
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

  return (
    <TaskbarStrip
      snapshot={snapshot}
      config={config}
      flyoutOpen={flyoutOpen}
      onToggleFlyout={handleToggleFlyout}
    />
  );
}
