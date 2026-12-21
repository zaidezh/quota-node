import assert from "node:assert/strict";
import test from "node:test";
import { updateTelemetry } from "../src/telemetryState.ts";

test("failed polls keep the New Link page mounted until telemetry recovers", () => {
  const initial = { data: null, pollError: null };
  const failure = { pollError: "offline" };
  assert.equal(updateTelemetry(initial, failure).data, null);

  const data = { node: {}, links: [] };
  let state = updateTelemetry(initial, { data });
  for (let i = 0; i < 3; i++) {
    state = updateTelemetry(state, failure);
    assert.equal(state.data, data);
    assert.equal(state.pollError, "offline");
  }
  const recovered = { node: {}, links: [{ id: "link-1" }] };
  assert.deepEqual(updateTelemetry(state, { data: recovered }), {
    data: recovered,
    pollError: null,
  });
});
