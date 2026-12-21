import assert from "node:assert/strict";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { createServer } from "vite";

test("engine renders confidence states, official errors and legacy telemetry in both languages", async (t) => {
  const server = await createServer({
    root: fileURLToPath(new URL("../", import.meta.url)),
    configFile: false,
    server: { middlewareMode: true, hmr: false, watch: null },
    optimizeDeps: { noDiscovery: true },
  });
  t.after(() => server.close());
  const { EngineStoragePage } = await server.ssrLoadModule("/src/components/NodeControlPages.tsx");
  const { useI18n } = await server.ssrLoadModule("/src/i18n.ts");
  const model = {
    pool: "codex", prefill_bp: 1, decode_bps: 1, kappa_bp_per_ktok: 1,
    residual_samples: 1, step_count: 1, mae_bp: 0.123,
  };
  const telemetry = {
    storage: { archive_blocks: [], archive_total_compressed_bytes: 0, wal_size_bytes: 0, wal_kb_per_hr: 0 },
    probe: {}, codec: {},
  };
  for (const lang of ["en", "zh"]) {
    const { t: labels } = useI18n(lang);
    const render = (fitting) => renderToStaticMarkup(createElement(EngineStoragePage, {
      t: labels, telemetry: { ...telemetry, fitting },
    }));
    const html = render({
      anchor_validation: {
        codex: {
          windows: 4,
          total_drop_windows: 6,
          rejected_windows: 1,
          explained_coverage_pct: 86.4,
          mae_pct: 0.105,
          bias_pct: -0.025,
          rel_err_pct: 52.5,
        },
        gemini: { windows: 0, mae_pct: null, bias_pct: null, rel_err_pct: null },
      },
      models: ["prior", "calibrating", "mixed", "verified", "drifted"].map((status) => ({
        ...model, model: status, status, mixed_windows: 2,
        oos_mae_pct: status === "verified" ? 0 : null,
      })),
    });
    for (const key of ["anchorValidation", "explainedCoverage", "rejectedTotal", "statePrior", "stateCalibrating", "stateMixed", "stateVerified", "stateDrifted"]) {
      assert.ok(html.includes(labels[key]), key);
    }
    for (const value of ["0.105%", "-0.025%", "52.5%", "86.4%", "1 / 6", "0.000%", "—", "0.123"]) {
      assert.ok(html.includes(value), value);
    }
    const legacy = render({ models: [{ ...model, model: "legacy", status: "locked" }] });
    assert.ok(legacy.includes(labels.stateLocked));
    assert.ok(!legacy.includes(labels.anchorValidation));
  }
});
