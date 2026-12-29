/** Real Blueprint driver + scoped DSH Tools + Bridge process + fake native
 * worker. Only the model's tool choice/turn is scripted. No provider call. */
import assert from "node:assert/strict";
import test from "node:test";
import { workflowHost, textResponse } from "../../xuanling-blueprint/test/managed-workflows/public-host-fixture.mjs";
import { HarnessRuntime } from "../bridge-client.mjs";
import * as plugin from "../index.mjs";
import { bridgeConfig } from "./support.mjs";
import {
  harness,
  definition,
  agentNode,
  runSaved,
  executeTool,
} from "../../xuanling-blueprint/test/runtime-contracts/agent-fixtures.mjs";
const { createRunTool } = plugin;

test("Blueprint binding waits for the Bridge terminal and exposes no process activity", async (t) => {
  const h = await harness(t, {
    config: { toolBindings: { nativeWorker: { tools: ["harness_run"] } } },
    onTurn: async (call) => {
      call.worker = await executeTool(call, "harness_run", {
        prompt: JSON.stringify({ scenario: "success", text: "BLUEPRINT WORKER FINAL" }),
      });
      assert.equal(call.worker.isError, false);
      assert.equal(call.worker.value.status, "completed");
      assert.equal(call.worker.value.cleanup.confirmed, true);
      call.finish(undefined, call.worker.value.worker_final_output);
    },
  });
  const runtime = new HarnessRuntime(bridgeConfig(h.root));
  t.after(() => runtime.dispose());
  h.nativeTools.register(createRunTool(runtime, h.ctx.get("workingDirectory")));
  const graph = definition([agentNode({ toolsetRefs: ["workerTool"] })], {
    worker: { kind: "agent", path: "lib/agents/worker.md" },
    workerTool: { kind: "mcp", bindingId: "nativeWorker" },
  });
  const { record } = await runSaved(h, graph);
  assert.equal(record.state, "succeeded");
  assert.equal(h.host.calls[0].worker.value.worker_final_output, "BLUEPRINT WORKER FINAL");
  assert.equal(JSON.stringify(record).includes("PROCESS-ONLY-MARKER"), false);
});

test("Blueprint node without the explicit binding cannot dispatch a native worker", async (t) => {
  let dispatched = 0;
  const h = await harness(t, {
    onTurn: async (call) => {
      call.worker = await executeTool(call, "harness_run", { prompt: "work" });
      call.finish();
    },
  });
  h.nativeTools.register(
    createRunTool(
      {
        config: { toolName: "harness_run" },
        start: async () => {
          dispatched++;
          assert.fail("undeclared native worker dispatched");
        },
      },
      h.ctx.get("workingDirectory"),
    ),
  );
  await runSaved(h);
  assert.equal(h.host.calls[0].worker.isError, true);
  assert.equal(dispatched, 0);
});

test("Cordis plugin settles through actual DSH subagents and sends one final parent notice", async (t) => {
  // Delegation must originate in the registered root, not an independently
  // constructed Blueprint task whose historical origin is "subagent".
  const h = await workflowHost(t, { script: [textResponse("acknowledged")] });
  const notices = [];
  h.ctx.on("agent/inbox/inserted", ({ agent, message }) => {
    if (agent === h.caller) notices.push(message);
  });
  const fiber = await h.ctx.plugin(plugin, bridgeConfig(h.root));
  assert.equal(h.ctx.subagents.getProvider("harness-bridge").inheritsParentContext, false);
  const activation = await h.ctx.subagents.startActivation({
    provider: "harness-bridge",
    label: "Native result",
    parent: h.caller,
    cwd: h.root,
    prompt: [
      { type: "text", text: JSON.stringify({ scenario: "success", text: "EXTERNAL FINAL" }) },
    ],
    signal: new AbortController().signal,
    delivery: "parent",
  });
  const result = await activation.result;
  assert.equal(result.stopReason, "completed");
  assert.deepEqual(result.output, [{ type: "text", text: "EXTERNAL FINAL" }]);
  await activation.dispose();
  await h.caller.whenIdle();
  assert.ok(activation.childId.startsWith("harness-"));
  assert.equal(notices.length, 1);
  assert.ok(JSON.stringify(notices).includes("EXTERNAL FINAL"));
  assert.equal(JSON.stringify(notices).includes("PROCESS-ONLY-MARKER"), false);
  await fiber.dispose();
  assert.equal(h.ctx.subagents.getProvider("harness-bridge"), undefined);
});
