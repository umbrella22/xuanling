import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { cp, mkdir, mkdtemp, writeFile } from 'node:fs/promises';
import { createRequire } from 'node:module';
import { join, resolve } from 'node:path';
import { pathToFileURL } from 'node:url';

const [runtimePrefix, binaryPath] = process.argv.slice(2);
assert.ok(runtimePrefix && binaryPath, 'usage: node serve-dsh-approval-fixture.mjs <isolated-dsh-install> <local-xuanling-mcp>');
const installation = resolve(runtimePrefix);
const binary = resolve(binaryPath);
const runtime = createRequire(join(installation, 'package.json'));
const { Client } = await import(pathToFileURL(runtime.resolve('@modelcontextprotocol/client')));
const { StdioClientTransport } = await import(pathToFileURL(runtime.resolve('@modelcontextprotocol/client/stdio')));
const root = await mkdtemp(join(installation, 'memory-assist-web-'));
const database = join(root, 'memory.db');
const namespace = 'synthetic-n';
const scope = { type: 'project', project_id: 'project-b' };
const target = 'minimum-api';

const writer = new Client({ name: 'memory-assist-web-fixture', version: '1' }, { versionNegotiation: { mode: 'auto' } });
async function seedCall(name, args) {
  const result = await writer.callTool({ name, arguments: { namespace, scope, proposal_id: target, ...args } });
  assert.equal(result.isError, false, JSON.stringify(result));
}
try {
  await writer.connect(new StdioClientTransport({ command: binary, args: ['--memory-db', database, '--tool-profile', 'memory'], stderr: 'ignore' }));
  await seedCall('memory_candidate_create', {
    idempotency_key: 'seed-api', proposer_id: 'fixture-operator',
    payload: { kind: 'fact', content: 'Minimum API 20', tags: ['xl:decision:minimum-api', 'xl:value:20'] },
  });
  await seedCall('memory_review', {
    idempotency_key: 'seed-api-review', reviewer_id: 'fixture-operator', expected_proposal_revision: 1, decision: 'approve',
  });
} finally {
  await writer.close();
}

const agentConfig = join(root, 'agent.json');
const controlConfig = join(root, 'control.json');
const binding = { version: 1, generation: 1, namespace, project_id: scope.project_id, database, read_scopes: [] };
await writeFile(agentConfig, JSON.stringify({ ...binding, mode: 'agent' }), { mode: 0o600 });
await writeFile(controlConfig, JSON.stringify({ ...binding, mode: 'control', actor_id: 'fixture-operator' }), { mode: 0o600 });

const integration = new URL('../../../integrations/deepseek-harness/xuanling-memory/', import.meta.url);
for (const file of ['memory-assist.mjs', 'memory-assist-approval.mjs']) {
  await cp(new URL(file, integration), join(root, file));
}
await cp(new URL('./dsh-fixture-provider.mjs', import.meta.url), join(root, 'provider.mjs'));

const workspace = join(root, 'workspace');
const workspacePlugin = join(root, 'isolated-workspace.mjs');
await mkdir(workspace);
await writeFile(workspacePlugin, `export const name = 'memory-assist-isolated-workspace';
export const inject = ['workspaceRegistry'];
export async function apply(ctx, config) {
  await ctx.workspaceRegistry.initializeDefault(async () => config.directory);
}
`);

const patch = join(root, 'fixture.json');
await writeFile(patch, JSON.stringify([
  ...['otel', 'session-telemetry-otel', 'deepseek-account', 'llm-deepseek', 'llm-deepseek-account',
    'session-title-first-prompt-llm'].map((id) => ({ id, disabled: true })),
  { id: 'agent-default-model', config: { provider: 'memory-assist-fixture', model: 'fixture' } },
  { insert: [
    { id: 'memory-assist-isolated-workspace', name: workspacePlugin, config: { directory: workspace } },
    { id: 'memory-assist-fixture-provider', name: join(root, 'provider.mjs') },
    {
      id: 'xuanling-memory-assist', name: join(root, 'memory-assist.mjs'),
      config: { binary, agentConfig, controlConfig, minimumApiTarget: { topic: target, recordId: target, revision: 1 } },
    },
  ] },
]));

const dshProfile = join(root, 'dsh-profile');
await mkdir(dshProfile);
const dsh = join(installation, 'node_modules/@deepseek-ai/dsh/lib/bin.js');
console.log(JSON.stringify({ workspace, database, agentConfig }));
const child = spawn(process.execPath, [dsh, '--profile', 'web', '--patch', patch, '--host', '127.0.0.1', '--port', '0', '--no-open'], {
  cwd: root, env: { PATH: process.env.PATH, DSH_HOME: dshProfile }, stdio: ['ignore', 'inherit', 'inherit'],
});
process.once('SIGINT', () => child.kill());
process.once('SIGTERM', () => child.kill());
const [code] = await once(child, 'exit');
process.exitCode = code ?? 0;
