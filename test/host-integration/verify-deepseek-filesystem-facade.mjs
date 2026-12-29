#!/usr/bin/env node

import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { existsSync } from "node:fs";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { hostPackages, installNativeRegistry, createSession, registry } from "./dsh-native-host.mjs";

function parseArgs(argv) {
  const options = { agentTools: false };
  for (let index = 0; index < argv.length; index += 1) {
    const flag = argv[index];
    if (flag === "--agent-tools") options.agentTools = true;
    else if (flag === "--dsh-root") options.dshRoot = argv[++index];
    else if (flag === "--xuanling-mcp-bin") options.binary = argv[++index];
    else throw new Error(`unknown or incomplete argument: ${flag ?? "<missing>"}`);
  }
  if (typeof options.dshRoot !== "string" || typeof options.binary !== "string") {
    throw new Error("usage: verify-deepseek-filesystem-facade.mjs --dsh-root <path> --xuanling-mcp-bin <path> [--agent-tools]");
  }
  return options;
}

function sha256(value) {
  return createHash("sha256").update(value).digest("hex");
}

async function verifyReadWindow(tools, workspace) {
  const file = { file_path: "window.log" };
  const longLine = "字".repeat(24_000); // exceeds the multi-line byte cap
  await writeFile(path.join(workspace, file.file_path), `first\n${longLine}\nlast\n`);
  const window = await tools.success("read", file);
  assert.equal(window.value.totalLines, 3);
  assert.deepEqual(window.value.lines, [{ number: 1, text: "first" }]);
  const retry = await tools.execute("read", { ...file, offset: 2 });
  assert.equal(retry.isError, true);
  assert.match(retry.error.message, /limit=1/);
  const single = await tools.success("read", { ...file, offset: 2, limit: 1 });
  assert.equal(single.value.lines.length, 1);
  assert.equal(single.value.lines[0].number, 2);
  assert.equal(sha256(single.value.lines[0].text), sha256(longLine));
}

async function verifyLiteralEdits(tools, workspace) {
  const file = { file_path: "literal.txt" };
  const target = path.join(workspace, file.file_path);
  const before = "one two\n";
  const after = "$& two\n";
  const created = await tools.mutate("write", { ...file, content: before });
  assert.equal(created.value.operation, "create");
  assert.equal(created.value.after_sha256, sha256(before));
  assert.equal(await readFile(target, "utf8"), before);
  assert.equal((await tools.success("file_hash", file)).value.digest, sha256(before));
  assert.deepEqual((await tools.success("read", file)).value.lines, [{ number: 1, text: "one two" }]);

  const files = [{ path: file.file_path, edits: [{ old: "one", new: "$&" }] }];
  for (const dry_run of [true, false]) {
    const result = await tools.mutate("edit_batch", { files, dry_run });
    assert.equal(result.value.dry_run, dry_run);
    assert.equal(result.value.files[0].before_sha256, sha256(before));
    assert.equal(result.value.files[0].after_sha256, sha256(after));
    assert.ok(result.value.files[0].diff.includes(`\n+${after}`));
    assert.equal(result.meta.diffs[0].newText, "$&");
    assert.equal(await readFile(target, "utf8"), dry_run ? before : after);
  }
  for (const dry_run of [true, false]) {
    const edited = await tools.mutate("edit", { ...file, old_string: "two", new_string: "$&", dry_run });
    assert.equal(edited.value.dry_run, dry_run);
    assert.equal(edited.value.before_sha256, sha256(after));
    assert.equal(edited.value.after_sha256, sha256("$& $&\n"));
    assert.ok(edited.value.diff.includes("\n+$& $&\n"));
    assert.equal(edited.meta.diffs[0].newText, "$&");
    assert.equal(await readFile(target, "utf8"), dry_run ? after : "$& $&\n");
  }
}

async function verifyAgentTools(tools, workspace) {
  const files = await tools.success("search", { glob: "*.txt" });
  assert.deepEqual(files.value.matches.map(({ path: file }) => path.basename(file)).sort(), ["contract.txt", "literal.txt"]);
  const matches = await tools.success("search", { query: "$&", literal: true, glob: "literal.txt" });
  assert.equal(matches.value.matches.length, 1);
  assert.equal(matches.value.matches[0].line_text, "$& $&");

  // The project runner invokes only this fixture, not a build or package manager.
  const windows = process.platform === "win32";
  const wrapper = windows ? "gradlew.bat" : "gradlew";
  const script = windows
    ? "@echo %1>>run.log\r\n@echo fixture %1\r\n"
    : '#!/bin/sh\necho "$1" >> run.log\necho "fixture $1"\n';
  await writeFile(path.join(workspace, wrapper), script, { mode: 0o700 });
  const project = await tools.success("project", {});
  assert.deepEqual(project.value.ecosystems, ["gradle"]);
  const action = { action: "check" };
  const command = await tools.success("project", action);
  assert.equal(command.value.program, windows ? wrapper : `./${wrapper}`);
  assert.deepEqual(command.value.args, ["check"]);
  assert.equal(existsSync(path.join(workspace, "run.log")), false);
  const run = await tools.success("run", action, `Run project check in ${workspace}`);
  assert.equal(run.value.success, true);
  assert.equal(run.value.exit_code, 0);
  assert.equal(run.value.stdout.trim(), "fixture check");
  assert.match(run.content[0].text, /fixture check/);
}

async function verifyChanges(tools, workspace) {
  const file = { file_path: "literal.txt" };
  const target = path.join(workspace, file.file_path);
  const reason = (action, id) => `${action} ChangeSet ${id} in ${workspace}`;
  const trial = await tools.mutate("edit", { ...file, old_string: "$& $&", new_string: "trial", reversible: true });
  const id = trial.value.change_id;
  assert.ok(id);
  assert.equal(await readFile(target, "utf8"), "trial\n");
  const premature = await tools.execute("changes", { action: "commit", change_id: id }, reason("commit", id));
  assert.equal(premature.isError, true);
  assert.match(premature.error.message, /XUANLING_VERIFY_REQUIRED/);
  const restored = await tools.success("changes", { action: "rollback", change_id: id }, reason("rollback", id));
  assert.equal(restored.value.state, "rolled_back");
  assert.equal(await readFile(target, "utf8"), "$& $&\n");

  await tools.success("read", file);
  const applied = await tools.mutate("edit_batch", {
    files: [{ path: file.file_path, edits: [{ old: "$& $&", new: "keep" }] }], reversible: true,
  });
  const change_id = applied.value.change_id;
  assert.ok(change_id && change_id !== id);
  const checked = await tools.success("changes", { action: "verify", check: "files", change_id });
  assert.equal(checked.value.state, "applied_awaiting_completion");
  assert.equal(checked.value.verification.success, true);
  // All three would have real side effects. No answerer is mounted for this batch.
  const denied = await tools.executeMany("changes", [
    { action: "verify", check: "test", change_id }, { action: "commit", change_id }, { action: "rollback", change_id },
  ]);
  for (const result of denied) {
    assert.equal(result.isError, true);
    assert.equal(result.error.message, 'tool "changes" requires approval, but no approval channel is available');
    assert.equal(result.error.info.code, "APPROVAL_UNAVAILABLE");
  }
  const status = await tools.success("changes", { action: "status", change_id });
  assert.deepEqual(status.value, checked.value);
  assert.equal((await readFile(path.join(workspace, "run.log"), "utf8")).trim(), "check");
  assert.equal(await readFile(target, "utf8"), "keep\n");
  const verified = await tools.success("changes", { action: "verify", change_id }, reason("verify", change_id));
  assert.deepEqual(verified.value.verification, { check: "test", success: true, exit_code: 0 });
  const committed = await tools.success("changes", { action: "commit", change_id }, reason("commit", change_id));
  assert.equal(committed.value.state, "committed");
  assert.equal(await readFile(target, "utf8"), "keep\n");
  const list = await tools.success("changes", { action: "list" });
  assert.deepEqual(list.value.changes.map((change) => change.state), ["rolled_back", "committed"]);
}

async function main() {
  const options = parseArgs(process.argv.slice(2));
  const { load, version, revision } = hostPackages(path.resolve(options.dshRoot));
  const binary = path.resolve(options.binary);
  const [cordis, bridge, nativeFs, facade] = await Promise.all([
    load("cordis"),
    load("dsh-mcp-client"),
    load("dsh-tool-fs"),
    import("../../integrations/deepseek-harness/xuanling-tools-replace/filesystem-facade.mjs"),
  ]);

  const ctx = new cordis.Context();
  const scratch = await mkdtemp(path.join(os.tmpdir(), "xuanling-dsh-facade-"));
  const workspace = path.join(scratch, "workspace");
  const dshHome = path.join(scratch, "home");
  const filePath = path.join(workspace, "contract.txt");
  const before = "alpha\nbeta\n";
  const after = "alpha\ngamma\n";

  try {
    await mkdir(workspace);
    await mkdir(dshHome);
    await writeFile(filePath, before, "utf8");
    await installNativeRegistry(ctx, load);
    await ctx.plugin((await load("dsh-fs-local")).default, { cwd: workspace });
    await ctx.plugin((await load("dsh-working-directory")).default, { defaultDirectory: workspace });
    await ctx.plugin(await load("dsh-fs-observation-policy"));
    await ctx.plugin((await load("dsh-attachment-local")).default, { dshHome });
    const facadeFiber = await ctx.plugin({
      name: facade.name,
      inject: facade.inject,
      apply(scope, config) {
        return facade.applyWithHost(scope, config, bridge.apply, nativeFs.apply);
      },
    }, {
      serverName: "xuanling",
      workspaceRoot: workspace,
      ...(options.agentTools ? { agentTools: true } : {}),
      transport: "stdio",
      command: binary,
      cwd: workspace,
      env: { HOME: dshHome, USERPROFILE: dshHome, PATH: workspace },
      args: ["--workspace-root", workspace, "--memory-db", path.join(workspace, "memory.db")],
      toolCallTimeoutMs: 60_000,
    });

    const session = await createSession(ctx, load, workspace, "facade-test");
    const actor = { signal: new AbortController().signal, agent: { ctx, session } };
    const tools = registry(ctx, actor);
    const names = tools.names();
    const expected = ["edit", "edit_batch", "file_hash", "read", "read_image", "write"];
    if (options.agentTools) expected.push("changes", "project", "run", "search");
    assert.deepEqual(names, expected.sort());
    assert.equal(names.some((toolName) => toolName.startsWith("mcp__xuanling__")), false);
    assert.equal(ctx.tools.get("read_image").presentCall({ file_path: "image.png" }).card, "generic");

    const file = { file_path: "contract.txt" };
    const invalidImage = await tools.execute("read_image", file);
    assert.equal(invalidImage.isError, true);
    assert.match(invalidImage.error.message, /[.]txt extension does not declare a supported image format/);
    const readResult = await tools.success("read", file);
    assert.equal(readResult.value.path, filePath);
    assert.deepEqual(readResult.value.lines, [{ number: 1, text: "alpha" }, { number: 2, text: "beta" }]);
    assert.equal(ctx.tools.get("read").presentResult(file, readResult).card, "read");
    const observedTarget = await ctx.fs.resolve(file.file_path, { cwd: workspace, signal: actor.signal });
    const observedIntent = await ctx.waterfall("fs/edit-intent", observedTarget, actor, () => undefined);
    assert.equal(observedIntent.version, (await ctx.fs.stat(observedTarget, actor.signal)).version);
    await verifyReadWindow(tools, workspace);

    // Run mutations through the real registry and ApprovalService, not the tool body directly.
    const approvalFiber = await ctx.plugin((await load("dsh-user-approval")).default);
    session.append("turn/start", { turn: 1 });
    const editArgs = { ...file, old_string: "beta", new_string: "gamma" };
    const editResult = await tools.mutate("edit", editArgs);
    assert.equal(editResult.value.before_sha256, sha256(before));
    assert.equal(editResult.value.after_sha256, sha256(after));
    assert.equal(ctx.tools.get("edit").presentResult(editArgs, editResult).card, "diff");
    assert.equal(await readFile(filePath, "utf8"), after);
    await verifyLiteralEdits(tools, workspace);
    if (options.agentTools) {
      await verifyAgentTools(tools, workspace);
      await verifyChanges(tools, workspace);
    }
    session.append("turn/end", { turn: 1, reason: { kind: "completed" } });
    await approvalFiber.dispose();

    const denied = await tools.execute("edit", { ...file, old_string: "gamma", new_string: "delta" });
    assert.equal(denied.isError, true);
    assert.equal(denied.error.message, "XuanLing filesystem mutation via edit");
    assert.equal(await readFile(filePath, "utf8"), after, "failed approval must not mutate the file");
    if (options.agentTools) {
      const deniedRun = await tools.execute("run", { action: "test" });
      assert.equal(deniedRun.isError, true);
      assert.equal(deniedRun.error.message, `Run project test in ${workspace}`);
      const log = await readFile(path.join(workspace, "run.log"), "utf8");
      assert.deepEqual(log.trim().split(/\r?\n/), ["check", "test"]);
    }

    await facadeFiber.dispose();
    assert.deepEqual(tools.names(), []);
    const nativeFiber = await ctx.plugin(nativeFs);
    const nativeNames = tools.names();
    assert.deepEqual(
      nativeNames,
      ["apply_patch", "edit", "read", "read_image", "write"],
      "disabling replacement restores the native filesystem surface",
    );
    const nativeRead = await tools.success("read", file);
    assert.equal(nativeRead.value.lines[1].text, "gamma");
    await tools.success("write", { ...file, content: before });
    assert.equal(await readFile(filePath, "utf8"), before);
    await nativeFiber.dispose();
    assert.deepEqual(tools.names(), []);

    return {
      dsh_version: version,
      dsh_revision: revision,
      dsh_tools_api: "native-batch",
      native_tools: nativeNames,
      tools: names,
      read_card: true,
      diff_card: true,
      bounded_read_and_retry: true,
      literal_replacement_preview_and_commit: true,
      approved_mutations: tools.approvals,
      ...(options.agentTools ? { changes_approval_fail_closed: true, changes_commit_and_rollback: true } : {}),
      native_read_write: true,
      observation_policy_bound: true,
      approval_fail_closed: true,
      replacement_disable_restores_native: true,
      before_sha256: sha256(before),
      after_sha256: sha256(after),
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
