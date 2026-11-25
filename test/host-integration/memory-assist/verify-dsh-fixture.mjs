import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { cp, mkdir, mkdtemp, rename, rm, writeFile } from 'node:fs/promises';
import { createRequire } from 'node:module';
import { join, resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import { promisify } from 'node:util';

const [runtimePrefix, binaryPath] = process.argv.slice(2);
assert.ok(runtimePrefix && binaryPath, 'usage: node verify-dsh-fixture.mjs <isolated-dsh-install> <local-xuanling-mcp>');
const binary = resolve(binaryPath);
const runtime = createRequire(join(resolve(runtimePrefix), 'package.json'));
const { Client } = await import(pathToFileURL(runtime.resolve('@modelcontextprotocol/client')));
const { StdioClientTransport } = await import(pathToFileURL(runtime.resolve('@modelcontextprotocol/client/stdio')));
const dsh = join(resolve(runtimePrefix), 'node_modules/@deepseek-ai/dsh/lib/bin.js');
const root = await mkdtemp(join(resolve(runtimePrefix), 'memory-assist-fixture-'));
const scope = {type: 'project', project_id: 'project-a'};
const sql = join(root, 'memory.db');
const launch = promisify(execFile);

try {
  const writer = new Client({ name: 'memory-assist-fixture', version: '1' }, { versionNegotiation: { mode: 'auto' } });
  const call = async (name, args) => {
    const result = await writer.callTool({name, arguments: args});
    assert.equal(result.isError, false, JSON.stringify(result));
    return result.structuredContent;
  };
  try {
    await writer.connect(new StdioClientTransport({command: binary, args: ['--memory-db', sql, '--tool-profile', 'memory'], stderr: 'ignore'}));
    await call('memory_candidate_create', {
      proposal_id: 'b2-observation', idempotency_key: 'fixture-propose', proposer_id: 'fixture-operator',
      namespace: 'synthetic-n', scope,
      payload: {
        kind: 'solution', content: 'B2 局刷横纹。全刷正常。private-fixture-canary /secret/log',
        tags: ['xl:board:b2', 'xl:symptom:horizontal-stripes', 'xl:condition:partial', 'xl:condition:full-ok', 'xl:check:dma-input'],
      },
    });
    await call('memory_review', {proposal_id:'b2-observation', idempotency_key:'fixture-review', reviewer_id:'fixture-operator',
      namespace:'synthetic-n', scope, expected_proposal_revision:1, decision:'approve'});
  } finally {
    await writer.close();
  }
  const agentConfig = join(root, 'agent.json');
  const grantedBinding = {
    version:1, mode:'agent', database:sql, generation:1, namespace:'synthetic-n', project_id:'project-b', read_scopes:[scope],
    hardware: {
      current_board:'s31', boards:[{id:'s31',chip_family:'fixture-family'},{id:'b2',chip_family:'fixture-family'}],
      symptoms:[{id:'horizontal-stripes', aliases:['横纹']}],
      conditions:[{id:'partial', aliases:['局刷']},{id:'full-ok', aliases:['全刷正常']}],
      checks:[{id:'dma-input'}],
    },
  };
  const publishBinding = async (binding) => {
    const staging = `${agentConfig}.next`;
    await writeFile(staging, JSON.stringify(binding), {mode:0o600});
    await rename(staging, agentConfig);
  };
  await publishBinding(grantedBinding);
  const integration = new URL('../../../integrations/deepseek-harness/xuanling-memory/', import.meta.url);
  for (const file of ['memory-assist.mjs', 'memory-assist-approval.mjs']) {
    await cp(new URL(file, integration), join(root, file));
  }
  await cp(new URL('./dsh-fixture-provider.mjs', import.meta.url), join(root, 'provider.mjs'));
  const patch = join(root, 'fixture.json');
  await writeFile(patch, JSON.stringify([
    ...['otel','session-telemetry-otel','deepseek-account','llm-deepseek','llm-deepseek-account','session-title-first-prompt-llm',
      'session-persistence-jsonl','session-query-sqlite','session-projection-cache'].map((id) => ({id, disabled:true})),
    {id:'agent-default-model', config:{provider:'memory-assist-fixture',model:'fixture'}},
    {insert:[
      {id:'memory-assist-fixture-provider', name:join(root,'provider.mjs')},
      {id:'xuanling-memory-assist', name:join(root,'memory-assist.mjs'), config:{binary,agentConfig}},
    ]},
  ]));
  const dshHome = join(root,'dsh-profile');
  await mkdir(dshHome);
  const run = async (userText) => {
    const { stdout, stderr } = await launch(process.execPath, [dsh, '--profile','headless','--patch',patch,'--json',userText], {
      cwd: root, env: { PATH: process.env.PATH, DSH_HOME: dshHome }, timeout: 12000,
    });
    assert.doesNotMatch(stdout + stderr, /private-fixture-canary|\/secret\/log/);
    const records = stdout.trim().split('\n').map((line) => JSON.parse(line));
    const rendered = records.find((event) => typeof event.text === 'string' && event.text.startsWith('MEMORY_ASSIST_FIXTURE'));
    assert.ok(rendered, `expected a fixture provider response: ${stdout}\n${stderr}`);
    return JSON.parse(rendered.text.slice('MEMORY_ASSIST_FIXTURE '.length));
  };
  const reference = await run('全刷正常，局刷出现横纹');
  assert.equal(reference.length, 1);
  assert.equal(reference[0].role, 'user');
  const item = reference[0].data.items[0];
  assert.equal(item.record_id, 'b2-observation');
  assert.equal(item.observed_board, 'b2');
  assert.equal(item.revision, 1);
  assert.equal(item.current_board_verification, 'pending');
  assert.deepEqual(await run('仅有 Rust 工具链信息'), []);

  // Keep the adapter alive across fresh stdio calls. A re-published older
  // grant must not acquire authority just because the MCP child restarted.
  const { apply } = await import(pathToFileURL(join(root, 'memory-assist.mjs')));
  const tools = new Map();
  apply({ on() {}, tools: { register(tool) { tools.set(tool.name, tool); } } }, { binary, agentConfig });
  const search = () => tools.get('xuanling_memory_assist_search').execute({symptom:'横纹'}, {});
  const get = () => tools.get('xuanling_memory_assist_get').execute({scope, record_id:'b2-observation', revision:1}, {});
  assert.equal((await search()).items[0].record_id, 'b2-observation');
  await publishBinding({...grantedBinding, generation:2, read_scopes:[]});
  assert.deepEqual((await search()).items, []);
  await publishBinding(grantedBinding);
  await assert.rejects(search, /Memory Assist request unavailable/);
  await assert.rejects(get, /Memory Assist request unavailable/);
  await publishBinding({...grantedBinding, generation:2});
  await assert.rejects(search, /Memory Assist request unavailable/);
  await publishBinding({...grantedBinding, generation:3});
  assert.equal((await get()).item.content_sha256, item.content_sha256);

  // These consecutive u64 values would compare equal after Number rounding.
  await publishBinding({...grantedBinding, generation:JSON.rawJSON('9007199254740992'), read_scopes:[]});
  assert.deepEqual((await search()).items, []);
  await publishBinding({...grantedBinding, generation:JSON.rawJSON('9007199254740993')});
  assert.equal((await get()).item.content_sha256, item.content_sha256);
  console.log(JSON.stringify({
    host: 'DSH headless', provider: 'synthetic', positive: 1, negative: 0, role: 'user',
    observedBoard: 'b2', revision: 1, revokedRead: 0, olderAndReusedGenerationsRejected: true,
    restoredAtHigherGeneration: true, u64GenerationsComparedExactly: true,
  }));
} finally {
  await rm(root, {recursive: true, force: true});
}
