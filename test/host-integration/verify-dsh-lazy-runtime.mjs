#!/usr/bin/env node

import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { mkdtemp, realpath, rm, stat } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { pathToFileURL } from "node:url";

import { parseArgs, requiredArg } from "../../npm/scripts/shared.mjs";

const args = parseArgs(process.argv.slice(2));
const profileRoot = path.resolve(requiredArg(args, "profile-root"));
const bundleName = requiredArg(args, "bundle");
const memoryBundle = "@xuanling-rs/xuanling-dsh-memory";
if (bundleName !== memoryBundle && bundleName !== "@xuanling-rs/xuanling-dsh-tools") {
  throw new Error(`--bundle must be ${memoryBundle} or @xuanling-rs/xuanling-dsh-tools`);
}
const expectedVersion = requiredArg(args, "expected-version");
const workspaceRoot = await realpath(path.resolve(requiredArg(args, "workspace-root")));
if (!(await stat(workspaceRoot)).isDirectory()) {
  throw new Error(`--workspace-root must name a directory: ${workspaceRoot}`);
}
const binaryOverride = args.binary === undefined
  ? undefined
  : await realpath(path.resolve(requiredArg(args, "binary")));
if (binaryOverride !== undefined && !(await stat(binaryOverride)).isFile()) {
  throw new Error(`--binary must name a file: ${binaryOverride}`);
}

const profileRequire = createRequire(pathToFileURL(path.join(profileRoot, "package.json")));
const wrapperPath = profileRequire.resolve(`${bundleName}/lazy-mcp-client.mjs`);
const bundleRequire = createRequire(wrapperPath);
const launcherPath = bundleRequire.resolve("@xuanling-rs/xuanling-mcp/bin/xuanling-mcp.js");
// Resolve the exact Cordis and registry peers of the installed bridge. The
// server namespace and connection cleanup belong to a real Cordis fiber.
const bridgeRequire = createRequire(bundleRequire.resolve("@deepseek-ai/dsh-mcp-client"));
const peer = (name) => import(pathToFileURL(bridgeRequire.resolve(`@deepseek-ai/${name}`)).href);
const { Context } = await peer("cordis");
const { NativeToolRegistry } = await peer("dsh-tools/pipeline");
const wrapper = await import(pathToFileURL(wrapperPath).href);

async function probe(memory, memoryDb) {
  const ctx = new Context();
  const registered = new NativeToolRegistry();
  const names = () => registered.getAll().map(({ name }) => name).sort();
  const rawName = memory ? "memory_search" : "system_info";
  const adapter = memory ? "schema-adapter.mjs" : "mcp-result-adapter.mjs";
  try {
    ctx.provide("tools", registered);
    const fiber = await ctx.plugin(wrapper, {
      serverName: "xuanling",
      transport: "stdio",
      command: process.execPath,
      args: [
        profileRequire.resolve(`${bundleName}/${adapter}`),
        "--binary", binaryOverride ?? process.execPath, "--",
        ...(binaryOverride === undefined ? [launcherPath] : []),
        "--workspace-root", workspaceRoot, "--memory-db", memoryDb,
        ...(memory ? ["--tool-profile", "memory"] : []),
      ],
      toolCallTimeoutMs: 120000,
    });
    const initialTools = names();
    assert.deepEqual(initialTools, ["mcp_catalog__xuanling"]);
    const catalog = registered.get("mcp_catalog__xuanling");
    if (memory) {
      await assert.rejects(catalog.execute({ query: "system_info", activate: "system_info" }), /XUANLING_CATALOG_UNKNOWN_TOOL/);
      assert.deepEqual(names(), initialTools);
    }
    const activation = await catalog.execute({ query: rawName, activate: rawName });
    assert.equal(activation.activated, rawName);
    assert.deepEqual(activation.active_tools, [rawName]);
    assert.deepEqual(names(), [`mcp__xuanling__${rawName}`, "mcp_catalog__xuanling"]);
    const tool = registered.get(`mcp__xuanling__${rawName}`);
    const input = memory ? {
      namespace: "dsh-lazy-verifier", scope: { type: "global" }, query: "isolated probe", candidate_limit: 10, limit: 1,
    } : {};
    const { structuredContent } = await tool.execute(input, { signal: new AbortController().signal });
    const surface = {
      initial_tools: initialTools,
      catalog_total: activation.total_tools,
      activated: activation.activated,
      active_tools: activation.active_tools,
      final_tools: names(),
    };
    await fiber.dispose();
    assert.deepEqual(names(), [], "lazy DSH plugin leaked registrations");
    return { surface, structuredContent };
  } finally {
    await ctx.fiber.dispose();
  }
}

// Check the binary identity in its own short-lived context. Memory exposes
// no system_info; test its actual nine-tool profile in a fresh loader below.
const scratch = await mkdtemp(path.join(os.tmpdir(), "xuanling-dsh-lazy-"));
try {
  const { structuredContent: identity, surface } = await probe(false, path.join(scratch, "identity.db"));
  assert.equal(identity?.xuanling_version, expectedVersion, "system_info version mismatch");
  assert.equal(identity?.mcp_contract_version, "3", "system_info contract mismatch");
  let selected = surface;
  if (bundleName === memoryBundle) {
    const memory = await probe(true, path.join(scratch, "memory.db"));
    assert.equal(memory.surface.catalog_total, 9);
    assert.equal(memory.structuredContent?.scope_mode, "exact");
    assert.deepEqual(memory.structuredContent.items, []);
    selected = memory.surface;
  }
  const report = {
    schema_version: 1,
    bundle: bundleName,
    runtime_source: binaryOverride === undefined ? "profile_launcher" : "candidate_binary",
    ...selected,
    xuanling_version: identity.xuanling_version,
    mcp_contract_version: identity.mcp_contract_version,
  };
  process.stdout.write(`${JSON.stringify(report)}\n`);
} finally {
  await rm(scratch, { recursive: true, force: true });
}
