import type { NodeTelemetryPayload } from "./types";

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
