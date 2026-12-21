import React, { useCallback, useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { TelemetrySnapshot, UserConfig } from "./types";
import { TaskbarStrip } from "./components/TaskbarStrip";
import { FlyoutPanel } from "./components/FlyoutPanel";
import { DashboardWindow } from "./components/DashboardWindow";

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
    invoke<UserConfig>("get_config")
      .then((c) => setConfig(c))
      .catch(() => {});
    invoke<TelemetrySnapshot>("get_telemetry")
      .then((snap) => setSnapshot(snap))
      .catch(() => {});

    const unsubTelemetry = listen<TelemetrySnapshot>("telemetry-update", (ev) => {
      setSnapshot(ev.payload);
    });
    const unsubCfg = listen<UserConfig>("config-updated", (ev) => {
      setConfig(ev.payload);
    });
    const unsubFlyout = listen<boolean>("flyout-state", (ev) => {
      setFlyoutOpen(Boolean(ev.payload));
    });
    const unsubMat = listen<string>("material-changed", (ev) => {
      setConfig((prev) => ({
        ...prev,
        material: ev.payload === "acrylic" ? "acrylic" : "solid",
      }));
    });

    return () => {
      unsubTelemetry.then((f) => f());
      unsubCfg.then((f) => f());
      unsubFlyout.then((f) => f());
      unsubMat.then((f) => f());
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
    setSnapshot(fresh);
  }, []);

  const handleUpdateConfig = useCallback((next: UserConfig) => {
    setConfig(next);
    invoke<UserConfig>("update_config", { newConfig: next })
      .then((saved) => setConfig(saved))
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
