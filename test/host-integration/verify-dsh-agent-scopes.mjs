#!/usr/bin/env node

import assert from "node:assert/strict";
import { mkdir, mkdtemp, readFile, realpath, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { parseArgs } from "node:util";
import * as facade from "../../integrations/deepseek-harness/xuanling-tools-replace/filesystem-facade.mjs";
import { hostPackages, installNativeRegistry, registry } from "./dsh-native-host.mjs";

const nativeNames = ["apply_patch", "edit", "read", "read_image", "write"];
const replacement = ["changes", "edit", "edit_batch", "file_hash", "project", "read", "read_image", "run", "search", "write"];
const file = { file_path: "example.txt" };

// Keep the shipped preset IDs and registry topology, omitting unrelated Web UI,
// model providers and credential plugins. The Loader resolves from the tested CLI.
async function install(ctx, { load, baseUrl }, { home, root }) {
  ctx.baseUrl = baseUrl;
  await ctx.plugin((await load("cordis-plugin-loader")).default, { baseUrl });
  await installNativeRegistry(ctx, load);
  const plugin = async (name, config) => ctx.plugin((await load(`dsh-${name}`)).default, config);
  await plugin("fs-local", { cwd: root });
  await plugin("working-directory", { defaultDirectory: root });
  await plugin("attachment-local", { dshHome: home });
  await ctx.plugin(await load("dsh-fs-observation-policy"));
  await plugin("session-store");
  await plugin("llm");
  await plugin("agent");
  await plugin("agent-loop");
  await plugin("agent-preset-registry", { default: "standard" });
  await plugin("user-approval");
  await plugin("subprocess-local");
  await plugin("sandbox-local");
  await plugin("sandbox-policy", { workspaceRoot: root, mode: "workspace-write" });
  await plugin("ptc-runtime-node");
  for (const id of ["standard", "ptc", "minimal", "chat", "cordis"]) {
    const plugins = [{ id: "tool-fs", name: "@deepseek-ai/dsh-tool-fs" }];
    if (id === "ptc") plugins.push({ id: "tool-registry-ptc", name: "@deepseek-ai/dsh-tool-registry-ptc" });
    if (id === "chat") plugins.splice(0, 1, {
      id: "tool-registry-native", name: "@deepseek-ai/dsh-tool-registry-native", config: { allow: ["web_search", "web_fetch"] },
    });
    await plugin("agent-preset", { id, plugins });
  }
}

async function create(ctx, preset, cwd, setup) {
  const handle = await ctx.agents.create({
    meta: { cwd, agentPreset: preset },
    async setup(scope, agent) {
      if (preset !== undefined) await ctx.agentPresets.mount(scope, preset);
      setup?.(scope, agent);
    },
  });
  const { agent } = handle;
  assert.equal(ctx.agents.get(agent.id), agent);
  assert.equal(ctx.agentPresets.composedPreset(agent.ctx), preset);
  const tools = registry(ctx, { agent, signal: new AbortController().signal });
  const get = (name) => ctx.tools.getRegistration(name, agent);
  return { ...handle, tools, get };
}

async function enable(ctx, { load }, { root, binary, home }) {
  const bridge = await load("dsh-mcp-client");
  const nativeFs = await load("dsh-tool-fs");
  return ctx.plugin({
    name: facade.name, inject: facade.inject,
    apply(scope, config) {
      return facade.applyWithHost(scope, config, (child, options) => bridge.apply(child, bridge.Config(options)), nativeFs.apply);
    },
  }, {
    serverName: "xuanling", scopeToAgent: true, agentTools: true,
    workspaceRoot: root, transport: "stdio", command: binary, cwd: root,
    args: ["--workspace-root", root, "--memory-db", path.join(home, "memory.db")],
    env: { HOME: home, USERPROFILE: home, PATH: root },
  });
}

async function verifyCalls(standard, ptc, root) {
  const target = path.join(root, file.file_path);
  const edit = { ...file, old_string: "root", new_string: "changed" };
  const direct = await ptc.tools.execute("read", file);
  assert.equal(direct.isError, true);
  assert.equal(direct.error.info.code, "UNKNOWN_TOOL");
  ptc.agent.session.append("turn/start", { turn: 1 });
  const program = await ptc.tools.success("run_code", {
    description: "Preview the fixture edit through PTC",
    code: [
      `const fingerprint = await tools.file_hash(${JSON.stringify(file)})`,
      `await tools.read(${JSON.stringify(file)})`,
      `const staged = await tools.edit(${JSON.stringify({ ...edit, dry_run: true })})`,
      "inspect(fingerprint.digest === staged.before_sha256, staged.dry_run, typeof tools.apply_patch, typeof tools.read_image)",
    ].join("\n"),
  });
  assert.deepEqual(program.value.logs, ["true true undefined function\n"]);
  const blocked = await ptc.tools.execute("run_code", {
    description: "Attempt a fixture edit without approval",
    code: `await tools.edit(${JSON.stringify(edit)})`,
  });
  assert.equal(blocked.isError, true);
  assert.match(blocked.error.message, /tool "edit" requires approval, but no approval channel is available/);
  ptc.agent.session.append("turn/end", { turn: 1, reason: { kind: "completed" } });
  assert.equal(await readFile(target, "utf8"), "root\n");
  const { tools, agent } = standard;
  agent.session.append("turn/start", { turn: 1 });
  await tools.success("read", file);
  const preview = await tools.success("edit", { ...edit, dry_run: true });
  assert.equal(preview.value.dry_run, true);
  assert.equal(standard.get("edit").presentResult(edit, preview).card, "diff");
  assert.equal(await readFile(target, "utf8"), "root\n");
  const denied = await tools.execute("edit", edit);
  assert.equal(denied.isError, true);
  assert.equal(denied.error.info.code, "APPROVAL_UNAVAILABLE");
  assert.equal(await readFile(target, "utf8"), "root\n");
  const approved = await tools.mutate("edit", edit);
  assert.equal(approved.value.dry_run, false);
  assert.equal(await readFile(target, "utf8"), "changed\n");
  assert.deepEqual(tools.approvals, ["edit"]);
  agent.session.append("turn/end", { turn: 1, reason: { kind: "completed" } });
}

async function verify(ctx, packages, paths) {
  const { root, other } = paths;
  const standard = await create(ctx, "standard", root);
  const ptc = await create(ctx, "ptc", root);
  const image = standard.get("read_image");
  const ptcImage = ptc.get("read_image");
  const originalRead = standard.get("read");
  assert.deepEqual(standard.tools.names(), nativeNames);
  assert.deepEqual(ptc.tools.names(), ["run_code"]);
  assert.ok(image && ptcImage);
  const fiber = await enable(ctx, packages, paths);
  assert.deepEqual(ctx.tools.getAll(), [], "no global registrations");
  assert.deepEqual(standard.tools.names(), replacement);
  assert.notEqual(standard.get("read"), originalRead);
  assert.equal(standard.get("read_image"), image);
  assert.equal(ptc.get("read_image"), ptcImage);
  assert.deepEqual(ptc.tools.names(), ["run_code"]);
  assert.equal(ptc.get("file_hash"), standard.get("file_hash"));
  const cordis = await create(ctx, "cordis", root);
  assert.deepEqual(cordis.tools.names(), replacement);
  const minimal = await create(ctx, "minimal", root);
  const chat = await create(ctx, "chat", root);
  const restricted = await create(ctx, "standard", root, (scope) => scope.tools.restrict({ deny: ["write"] }));
  const outside = await create(ctx, "standard", other);
  assert.deepEqual(minimal.tools.names(), nativeNames);
  assert.deepEqual(chat.tools.names(), []);
  assert.deepEqual(restricted.tools.names(), nativeNames.filter((name) => name !== "write"));
  assert.deepEqual(outside.tools.names(), nativeNames);
  assert.equal(outside.get("read"), originalRead);
  assert.equal((await outside.tools.success("read", file)).value.lines[0].text, "other");
  await ctx.agentPresets.select(cordis.agent, "minimal");
  assert.deepEqual(cordis.tools.names(), nativeNames);
  await ctx.agentPresets.select(cordis.agent, "ptc");
  assert.deepEqual(cordis.tools.names(), ["run_code"]);
  assert.equal(cordis.get("file_hash"), standard.get("file_hash"));
  const id = cordis.agent.id;
  await cordis.dispose();
  assert.equal(ctx.agents.get(id), undefined);
  assert.deepEqual(standard.tools.names(), replacement);
  await ctx.workingDirectory.set(standard.agent, other);
  assert.deepEqual(standard.tools.names(), nativeNames);
  await ctx.workingDirectory.set(standard.agent, root);
  assert.deepEqual(standard.tools.names(), replacement);
  await ctx.workingDirectory.setHost(standard.agent, { id: "remote", cwd: root });
  assert.deepEqual(standard.tools.names(), nativeNames);
  await ctx.workingDirectory.setHost(standard.agent, null);
  assert.deepEqual(standard.tools.names(), replacement);
  await verifyCalls(standard, ptc, root);
  const limited = await create(ctx, "standard", root, (scope) => scope.tools.restrict({ allow: nativeNames }));
  assert.deepEqual(limited.tools.names(), nativeNames, "an allowlist cannot gain additional tools");
  await limited.dispose();
  const deniedRun = await create(ctx, "standard", root, (scope) => scope.tools.restrict({ deny: ["run"] }));
  assert.deepEqual(deniedRun.tools.names(), nativeNames);
  await deniedRun.dispose();
  const foreignRead = { ...originalRead, description: "Foreign scoped file reader" };
  const custom = await create(ctx, "standard", root, (scope) => scope.tools.register(foreignRead));
  assert.deepEqual(custom.tools.names(), nativeNames);
  assert.equal(custom.get("read"), foreignRead);
  const search = { ...originalRead, name: "search" };
  const conflict = await create(ctx, "standard", root, (scope) => scope.tools.register(search));
  assert.deepEqual(conflict.tools.names(), [...nativeNames, "search"].sort());
  assert.equal(conflict.get("search"), search);
  assert.equal(conflict.get("read"), originalRead);
  await custom.dispose();
  await conflict.dispose();
  // A host provider may load after XuanLing. It must not leave an ambiguous
  // inherited name or be removed when another Agent or the facade detaches.
  const releaseSearch = ctx.tools.register(search);
  assert.deepEqual(standard.tools.names(), [...nativeNames, "search"].sort());
  assert.equal(standard.get("search"), search);
  assert.equal(standard.get("read"), originalRead);
  await releaseSearch();
  assert.deepEqual(standard.tools.names(), replacement);
  // Headless composes the base file tools globally, without a preset row.
  const hostFs = await ctx.plugin(await packages.load("dsh-tool-fs"));
  const headless = await create(ctx, undefined, root);
  assert.deepEqual(headless.tools.names(), replacement);
  assert.equal(headless.get("read_image"), ctx.tools.get("read_image"));
  assert.deepEqual(ctx.tools.getAll().map(({ name }) => name).sort(), nativeNames);
  assert.deepEqual(chat.tools.names(), []);
  await fiber.dispose();
  assert.deepEqual(headless.tools.names(), nativeNames);
  await headless.dispose();
  await hostFs.dispose();
  assert.deepEqual(standard.tools.names(), nativeNames);
  assert.equal(standard.get("read"), originalRead);
  assert.equal(standard.get("read_image"), image);
  assert.equal(ptc.get("file_hash"), undefined);
  assert.equal(ptc.get("read_image"), ptcImage);
  for (const handle of [ptc, outside, restricted, minimal, chat, standard]) await handle.dispose();
  assert.deepEqual([...ctx.agents.list()], []);
}

async function main() {
  const { values } = parseArgs({ options: { "dsh-root": { type: "string" }, "xuanling-mcp-bin": { type: "string" } } });
  assert.ok(values["dsh-root"] && values["xuanling-mcp-bin"], "supply --dsh-root <path> --xuanling-mcp-bin <path>");
  const packages = hostPackages(path.resolve(values["dsh-root"]));
  const { Context } = await packages.load("cordis");
  const ctx = new Context();
  const scratch = await realpath(await mkdtemp(path.join(os.tmpdir(), "xuanling-dsh-scopes-")));
  try {
    const paths = { root: path.join(scratch, "root"), other: path.join(scratch, "other"),
      home: path.join(scratch, "home"), binary: path.resolve(values["xuanling-mcp-bin"]) };
    for (const directory of [paths.root, paths.other, paths.home]) await mkdir(directory);
    for (const name of ["root", "other"]) await writeFile(path.join(paths[name], file.file_path), `${name}\n`);
    await install(ctx, packages, paths);
    await verify(ctx, packages, paths);
    return {
      dsh_version: packages.version, dsh_revision: packages.revision, scoped_tools: replacement,
      standard_and_headless: true, ptc_preview_and_denial: true, restricted_and_conflicting_agents_unchanged: true,
      native_image_preserved: true, preset_and_workspace_switch: true, agent_and_plugin_disposal: true,
    };
  } finally {
    try {
      await ctx.fiber.dispose();
    } finally {
      await rm(scratch, { recursive: true, force: true });
    }
  }
}

process.stdout.write(`${JSON.stringify(await main())}\n`);
