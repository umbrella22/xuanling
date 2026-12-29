// Exercise the shipped facade against the compiled Rust server, without a user profile.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { mkdtemp, readFile, rm, stat, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { createInterface } from "node:readline";
import { applyWithHost } from "../../integrations/deepseek-harness/xuanling-tools-replace/filesystem-facade.mjs";

const binary = resolve(process.argv[2] ?? "target/debug/xuanling-mcp");
const root = await mkdtemp(join(tmpdir(), "xuanling-agent-contract-"));
const server = spawn(binary, ["--workspace-root", root, "--memory-db", join(root, "memory.db")], {
  cwd: root, stdio: ["pipe", "pipe", "inherit"],
});
const closed = new Promise((done) => { server.once("close", done); server.once("error", done); });
const output = createInterface({ input: server.stdout })[Symbol.asyncIterator]();
let id = 0;
function send(frame) {
  server.stdin.write(JSON.stringify({ jsonrpc: "2.0", ...frame }) + "\n");
}
async function request(method, params) {
  send({ method, params, id: ++id });
  for (;;) {
    const { value, done } = await output.next();
    assert.ok(!done, "MCP closed before sending a result");
    const reply = JSON.parse(value);
    if (reply.id !== id) continue;
    assert.equal(reply.error, undefined, JSON.stringify(reply.error));
    return reply.result;
  }
}

const tools = new Map();
const hooks = new Map();
const calls = [];
const host = {
  tools: { register(tool) { tools.set(tool.name, tool); return () => tools.delete(tool.name); } },
  fs: {
    async resolve(file, options) {
      const displayPath = resolve(options.cwd, file);
      return { targetKey: displayPath, displayPath };
    },
    async stat(target) {
      const s = await stat(target.displayPath, { bigint: true });
      return { type: s.isFile() ? "file" : "directory", version: `${s.ino}:${s.mtimeNs}` };
    },
  },
  on(name, callback) { hooks.set(name, callback); },
  emit() {},
  systemPrompt: {},
};
async function bridge(ctx) {
  await request("initialize", { protocolVersion: "2025-11-25", capabilities: {}, clientInfo: { name: "agent-contract", version: "1" } });
  send({ method: "notifications/initialized", params: {} });
  let cursor;
  do {
    const page = await request("tools/list", { cursor });
    for (const { name } of page.tools) {
      ctx.tools.register({
        name: `mcp__xuanling__${name}`,
        async execute(args) {
          const result = await request("tools/call", { name, arguments: args });
          const data = result.structuredContent;
          calls.push({ name, bytes: Buffer.byteLength(data?.content ?? "") });
          if (result.isError) throw new Error(JSON.stringify(data));
          return result;
        },
      });
    }
    cursor = page.nextCursor;
  } while (cursor);
}

const session = {};
const call = (name, args, owner = session) => {
  const exec = { agent: { session: owner }, signal: new AbortController().signal, name, arguments: args };
  return tools.get(name).execute(args, exec);
};
const file = "example.ts";
const body = () => readFile(join(root, file), "utf8");
const deadline = setTimeout(() => server.kill(), 30_000);
try {
  await applyWithHost(host, {
    serverName: "xuanling", workspaceRoot: root, transport: "stdio", command: binary, agentTools: true,
  }, bridge, async () => {});
  await writeFile(join(root, file), "tag\r\ntag\r\nTODO\r\n");
  const ref = { file_path: file };
  await call("read", ref);
  await assert.rejects(call("edit", { ...ref, old_string: "tag", new_string: "X" }), /multiple_matches|matches.*line/);
  const literal = "[$&] $$ $` $'";
  assert.ok(tools.has("search") && tools.has("project") && tools.has("run"));
  const gate = (exec, next) => hooks.get("tools/pre-execute")({ ...exec, definition: tools.get(exec.name) }, next);
  const allow = async () => ({ kind: "allow" });
  assert.equal((await gate({ name: "run", arguments: { action: "test" } }, allow)).kind, "ask");
  assert.equal((await gate({ name: "run" }, async () => ({ kind: "deny" }))).kind, "deny");
  assert.equal((await gate({ name: "edit", arguments: { dry_run: true } }, allow)).kind, "allow");
  await writeFile(join(root, "package.json"), JSON.stringify({ name: "example", scripts: { test: "node -e \"process.exit(0)\"" } }));
  const cmd = await call("project", { action: "test" });
  assert.deepEqual(cmd.args, ["run", "test"]);
  assert.deepEqual((await call("project", {})).ecosystems, ["node"]);
  const passing = await call("run", { action: "test" });
  assert.equal(passing.success, true, JSON.stringify(passing));
  assert.equal(passing.exit_code, 0);
  assert.match(tools.get("run").output.render({}, passing)[0].text, /passed .*exit 0/);
  await assert.rejects(async () => call("run", { action: "format_apply" }), /supported project action/);
  const source = await call("search", { query: "TODO", glob: "*.ts" });
  assert.equal(source.matches[0].line, 3);
  assert.equal((await call("search", { glob: "*.ts" })).matches.length, 1);
  const onePreview = await call("edit", { ...ref, old_string: "TODO", new_string: literal, dry_run: true });
  assert.equal(onePreview.dry_run, true);
  assert.match(await body(), /TODO/);
  const files = [{ path: file, edits: [{ old: "TODO", new: literal }] }];
  const preview = await call("edit_batch", { files, dry_run: true });
  assert.match(await body(), /TODO/);
  const applied = await call("edit", { ...ref, old_string: "TODO", new_string: literal });
  assert.equal(preview.files[0].after_sha256, applied.after_sha256);
  assert.equal(await body(), `tag\r\ntag\r\n${literal}\r\n`);
  const path = "slice.ts";
  const rows = Array.from({ length: 480 }, (_, i) => `export const quota${String(i + 1).padStart(3, "0")} = ${1000 + i}; // 基准值`);
  await writeFile(join(root, path), rows.join("\n") + "\n");
  calls.length = 0;
  const slice = await call("read", { file_path: path, offset: 249, limit: 3 });
  assert.equal(slice.totalLines, 480);
  assert.deepEqual(slice.lines.map(({ number, text }) => [number, text]), [249, 250, 251].map((n) => [n, rows[n - 1]]));
  assert.deepEqual(calls, [{ name: "fs_read_text", bytes: 129 }]);
  await assert.rejects(call("read", { file_path: path, offset: 481 }), /out of range/);
  const narrowed = await call("edit", { file_path: path, old_string: rows[249], new_string: "changed" });
  assert.match(narrowed.diff, /[+]changed/);
  assert.ok(JSON.stringify(narrowed).length < 2000);
  const changed = await readFile(join(root, path), "utf8");
  assert.equal(changed, rows.with(249, "changed").join("\n") + "\n");
  console.log("Three of 480 lines: 129/20640 source bytes, one MCP request, edit verified");
  const jumbo = "a".repeat(70_000) + "尾";
  await writeFile(join(root, path), `one\r\n${jumbo}\r\nthree`);
  const short = await call("read", { file_path: path });
  assert.deepEqual(short.lines, [{ number: 1, text: "one" }]);
  assert.match(tools.get("read").output.render({}, short)[0].text, /offset=2/);
  await assert.rejects(call("read", { file_path: path, offset: 2 }), /limit=1/);
  const middle = await call("read", { file_path: path, offset: 2, limit: 1 });
  assert.deepEqual(middle.lines, [{ number: 2, text: jumbo }]);
  await writeFile(join(root, path), "new bytes");
  await assert.rejects(call("edit", { file_path: path, old_string: "new", new_string: "wrong" }), /conflict/);
  assert.equal(await readFile(join(root, path), "utf8"), "new bytes");
  await writeFile(join(root, path), "");
  assert.deepEqual((await call("read", { file_path: path })).lines, []);
  assert.ok(tools.has("changes"), "a reversible edit must have a recovery tool");
  const changes = (action, change_id, options = {}, owner = session) => call("changes", { action, change_id, ...options }, owner);
  const file2 = "second.txt";
  await writeFile(join(root, file2), "other");
  await call("read", { file_path: file2 });
  const group = await call("edit_batch", { files: [
    { path: file, edits: [{ old: literal, new: "value" }] },
    { path: file2, edits: [{ old: "other", new: "another" }] },
  ], reversible: true });
  const id = group.change_id;
  assert.ok(id);
  assert.match(tools.get("edit_batch").output.render({}, group)[0].text, new RegExp(id));
  assert.deepEqual((await changes("list", undefined, {}, {})).changes, []);
  await assert.rejects(changes("rollback", id, {}, {}), /UNKNOWN_CHANGE/);
  assert.equal((await changes("status", id)).state, "applied_awaiting_completion");
  await assert.rejects(changes("commit", id), /VERIFY_REQUIRED/);
  assert.equal((await gate({ name: "changes", arguments: { action: "rollback" } }, allow)).kind, "ask");
  assert.equal((await gate({ name: "changes", arguments: { action: "verify" } }, allow)).kind, "ask");
  assert.equal((await gate({ name: "changes", arguments: { action: "status" } }, allow)).kind, "allow");
  assert.equal((await changes("verify", id)).verification.success, true);
  const project = join(root, "package.json");
  await writeFile(project, JSON.stringify({ name: "example", scripts: { test: "node -e \"process.exit(7)\"" } }));
  const failed = await changes("verify", id);
  assert.equal(failed.verification.success, false);
  assert.notEqual(failed.verification.exit_code, 0);
  await assert.rejects(changes("commit", id), /VERIFY_REQUIRED/);
  assert.equal((await changes("rollback", id)).state, "rolled_back");
  assert.equal(await body(), `tag\r\ntag\r\n${literal}\r\n`);
  assert.equal(await readFile(join(root, file2), "utf8"), "other");
  const modify = () => call("edit", { file_path: file2, old_string: "other", new_string: "other!", reversible: true });
  await assert.rejects(modify(), /NOT_OBSERVED/);
  await assert.rejects(changes("rollback", id), /CHANGE_STATE/);
  await call("read", { file_path: file2 });
  const final = await modify();
  assert.equal((await changes("verify", final.change_id, { check: "files" })).verification.check, "files");
  assert.equal((await changes("commit", final.change_id)).state, "committed");
  await assert.rejects(changes("rollback", final.change_id), /CHANGE_STATE/);
  const pending = await modify();
  await changes("verify", pending.change_id, { check: "files" });
  await writeFile(join(root, file2), "external content");
  await assert.rejects(changes("commit", pending.change_id), /changed|stale/i);
  assert.equal((await changes("rollback", pending.change_id)).state, "rollback_conflict");
  assert.equal(await readFile(join(root, file2), "utf8"), "external content");
  console.log("ChangeSets: project pass/fail, session isolation, commit, rollback and external conflict OK");
  console.log("Agent facade + live Rust MCP: OK");
} finally {
  server.stdin.end();
  await closed;
  clearTimeout(deadline);
  await rm(root, { recursive: true, force: true });
}
