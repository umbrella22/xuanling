import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { existsSync, realpathSync } from "node:fs";
import { createRequire } from "node:module";
import path from "node:path";
import { pathToFileURL } from "node:url";

// Resolve all host services from the same published CLI, never from a profile copy.
export function hostPackages(root) {
  // --dsh-root accepts either a built checkout or the CLI package in DSH_INSTALL_DIR.
  const checkout = existsSync(path.join(root, "apps", "cli", "package.json"));
  const cli = checkout ? path.join(root, "apps", "cli") : root;
  const manifest = realpathSync(path.join(cli, "package.json"));
  const resolveFromCli = createRequire(manifest);
  const { name, version, gitHead } = resolveFromCli(manifest);
  assert.equal(name, "@deepseek-ai/dsh", `not a DSH CLI package: ${cli}`);
  assert.equal(version, "0.4.0-rc.1", "use the pinned DSH integration-test runtime");
  const revision = checkout && existsSync(path.join(root, ".git"))
    ? execFileSync("git", ["-C", root, "rev-parse", "HEAD"], { encoding: "utf8" }).trim()
    : gitHead ?? null;
  const load = (pkg) => import(pathToFileURL(resolveFromCli.resolve(`@deepseek-ai/${pkg}`)).href);
  return { load, version, revision, baseUrl: pathToFileURL(manifest).href };
}

export async function installNativeRegistry(ctx, load) {
  // With no sessionPersistence plugin, test Session data lives only in memory.
  await ctx.plugin((await load("dsh-session-data-persisted")).default);
  await ctx.plugin((await load("dsh-session-projection")).default);
  await ctx.plugin((await load("dsh-system-prompt")).default);
  await ctx.plugin((await load("dsh-tools")).default);
  await ctx.plugin(await load("dsh-tool-registry-native"));
  assert.equal(typeof ctx.tools.getAll, "function", "DSH lib/ must match the 0.4 CLI manifest");
}

export async function createSession(ctx, load, workspace, id) {
  const { Session } = await load("dsh-session-store");
  const data = await ctx.sessionData.create(id, { cwd: workspace });
  ctx.effect(() => () => data.close());
  return Session.fromData(data, { mode: "create" });
}

export function registry(ctx, actor) {
  let serial = 0;
  const approvals = [];
  const names = () => ctx.tools.getAll(actor.agent).map((tool) => tool.name).sort();
  async function executeMany(name, inputs) {
    const calls = inputs.map((args) => ({
      type: "tool-call", id: `facade-${name}-${++serial}`, name, arguments: JSON.stringify(args),
    }));
    const { results } = await ctx.tools.execute({ ...actor, calls });
    assert.deepEqual(results.map(({ callId }) => callId), calls.map(({ id }) => id));
    return results.map(({ result }) => result);
  }
  const dispatch = async (name, args) => (await executeMany(name, [args]))[0];
  // Each positive approval is scoped to a single expected request. A preview
  // or read that unexpectedly asks has no answerer and must fail closed.
  async function execute(name, args, approvalReason) {
    if (approvalReason === undefined) return dispatch(name, args);
    let asked = false;
    const stop = ctx.on("approval/request", async ({ agent, toolName, reason }) => {
      if (asked || agent !== actor.agent || toolName !== name || reason !== approvalReason) return "rejected";
      asked = true;
      approvals.push(name);
      return "allowed-once";
    });
    try {
      const result = await dispatch(name, args);
      assert.ok(asked, `missing expected approval: ${approvalReason}`);
      return result;
    } finally {
      await stop();
    }
  }
  async function success(name, args, approvalReason) {
    const result = await execute(name, args, approvalReason);
    assert.equal(result.isError, false, `${name}: ${result.error?.message}`);
    return result;
  }
  const mutate = (name, args) => success(name, args,
    args.dry_run ? undefined : `XuanLing filesystem mutation via ${name}`);
  return { names, execute, executeMany, success, mutate, approvals };
}
