import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { test } from 'node:test';

const bundle = new URL('../../integrations/deepseek-harness/xuanling-memory/cordis.patch.yml', import.meta.url);

// The existing runtime composition is an explicit MCP client. Automatic
// recall needs a separate host-owned entry and event. Keep this contract as
// the regression guard for installations that never opt in.
test('memory assist O8 legacy bundle composes an explicit-only MCP client', async () => {
  const patch = await readFile(bundle, 'utf8');
  assert.match(patch, /'--tool-profile'\s*\n\s*- 'memory'/);
  assert.doesNotMatch(patch, /--memory-assist-config/);
  assert.match(patch, /transport: stdio/);
});

const { settleMemoryProposal } = await import('../../integrations/deepseek-harness/xuanling-memory/memory-assist-approval.mjs');

const pendingDiff = () => ({
  proposal: {
    status: 'pending', revision: 1, proposal_id: 'p26', namespace: 'synthetic-n',
    scope: { type: 'project', project_id: 'project-b' },
    target_record_id: 'minimum-api', target_revision: 1,
  },
  before: '20', after: '26', evidence_kind: 'user_decision', source_status: 'user_attested',
});

test('memory assist O5 sends the concrete diff through DSH approval once', async () => {
  const calls = [];
  const signal = new AbortController().signal;
  const control = { async call(...args) { calls.push(args); return { status: 'approved' }; } };
  const diff = pendingDiff();
  const approval = { async request(request) {
    assert.deepEqual(JSON.parse(request.reason), {
      action: 'approve', namespace: 'synthetic-n', project: 'project-b', proposal_id: 'p26',
      proposal_revision: 1, target_record_id: 'minimum-api', target_revision: 1,
      old_value: '20', proposed_value: '26', evidence_kind: 'user_decision', source_status: 'user_attested',
    });
    diff.proposal.proposal_id = 'changed-while-waiting';
    return 'allowed-once';
  } };
  assert.deepEqual(await settleMemoryProposal({ approval, control, diff, decision: 'approve', signal }), {
    status: 'settled', terminal: { status: 'approved' },
  });
  assert.equal(calls.length, 1);
  assert.equal(calls[0][0], 'memory_assist_review');
  assert.equal(calls[0][1].proposal_id, 'p26');
  assert.equal(calls[0][1].expected_proposal_revision, 1);
});

test('memory assist O5 denial, unavailable UI and cancelled grant leave the candidate pending', async () => {
  const control = { async call() { assert.fail('unexpected terminal call'); } };
  for (const outcome of ['rejected', 'unavailable', 'cancelled', 'fake-model-approval']) {
    const answer = await settleMemoryProposal({
      control, approval: { async request() { return outcome; } }, diff: pendingDiff(), decision: 'approve',
    });
    assert.equal(answer.status, {
      rejected: 'declined', unavailable: 'unavailable', cancelled: 'cancelled', 'fake-model-approval': 'unavailable',
    }[outcome]);
  }
  const cancellation = new AbortController();
  const cancelled = await settleMemoryProposal({
    control, approval: { async request() { cancellation.abort(); return 'allowed-once'; } },
    diff: pendingDiff(), decision: 'approve', signal: cancellation.signal,
  });
  assert.equal(cancelled.status, 'cancelled');
});

const { makePreStep, apply: applyMemoryAssist } = await import('../../integrations/deepseek-harness/xuanling-memory/memory-assist.mjs');

const fixtureBinding = () => ({ digest: 'generation-1', config: {taxonomy: {
  current_entity: 's31', entities: [{id: 's31'}],
  symptoms: [{id: 'horizontal-stripes', aliases: ['横纹']}],
  conditions: [{id: 'partial-refresh', aliases: ['局刷']}],
}} });
const userMessage = (text, kind = 'user') => ({ role: 'user', source: { kind }, content: [{ type: 'text', text }] });
const sourceRecord = {record_id: 'b2-memory', revision: 1, observed_entity: 'b2', current_entity_verification: 'pending'};

test('memory assist O3/O8 uses one automatic call per user turn and appends user-role reference data', async () => {
  let binding = fixtureBinding();
  const calls = [];
  const hook = makePreStep({
    readConfiguration: async () => binding,
    agentClient: { async call(name, request) { calls.push([name, request]); return {items: [sourceRecord]}; } },
  });
  const event = (turn, message, session) => ({ agent: {session}, turn, messages: [message], signal: new AbortController().signal });
  const run = (value, messages = value.messages) => hook(value, async () => ({kind: 'enter', messages}));
  const session = {};
  const ordinary = userMessage('全刷正常，局刷有横纹');
  const first = await run(event(1, ordinary, session));
  assert.deepEqual(calls, [['memory_assist_search', {symptom: 'horizontal-stripes', conditions: ['partial-refresh'], mode: 'automatic'}]]);
  assert.equal(first.messages[0], ordinary);
  assert.equal(first.messages[1].role, 'user');
  assert.equal(first.messages[1].source.kind, 'xuanling-memory-assist');
  assert.deepEqual(JSON.parse(first.messages[1].content[0].text.split('\n')[1]), {items: [sourceRecord]});
  assert.equal((await run(event(1, ordinary, session))).messages.length, 1);
  assert.equal((await run(event(2, first.messages[1], session))).messages.length, 1);
  assert.equal((await run(event(3, ordinary, session))).messages.length, 1);
  assert.equal(calls.length, 2);
  assert.equal((await run(event(1, ordinary, {}))).messages.length, 2);
  assert.equal(calls.length, 3);
  const revoked = await hook(event(4, ordinary, session), async () => {
    binding = {...binding, digest: 'revoked'};
    return {kind: 'enter', messages: [ordinary]};
  });
  assert.equal(revoked.messages.length, 1);
  assert.equal(calls.length, 4);
  assert.equal((await run(event(5, userMessage('仅 Rust'), session))).messages.length, 1);
  assert.equal(calls.length, 4);
});

test('memory assist O3 cancellation and late result are settled once', async () => {
  const outcomes = [];
  const abort = new AbortController();
  let unblock;
  const hook = makePreStep({
    readConfiguration: async () => fixtureBinding(), onOutcome: (value) => outcomes.push(value),
    agentClient: { call() {
      return new Promise((resolve) => { unblock = resolve; abort.abort(); });
    } },
  });
  const ordinary = userMessage('局刷横纹');
  const response = await hook({agent: { session: {} }, messages: [ordinary], turn: 1, signal: abort.signal}, async () => ({kind:'enter', messages:[ordinary]}));
  unblock({items: [sourceRecord]});
  assert.deepEqual(response.messages, [ordinary]);
  assert.deepEqual(outcomes, ['cancelled']);
});

test('memory assist O8 opt-in DSH registers only explicit read capabilities', () => {
  const tools = [];
  const events = [];
  applyMemoryAssist({ on: (event) => events.push(event), tools: { register: (tool) => tools.push(tool) } }, {
    binary: new URL(import.meta.url).pathname,
    agentConfig: new URL(import.meta.url).pathname,
  });
  assert.deepEqual(events, ['agent/pre-step']);
  assert.deepEqual(tools.map((tool) => tool.name), ['xuanling_memory_assist_search', 'xuanling_memory_assist_get']);
  assert.ok(tools.every((tool) => tool.output.schema.type === 'object'));

  const [search, get] = tools;
  const render = (tool, value) => JSON.parse(tool.output.render({}, value)[0].text);
  const empty = Object.freeze({items: []});
  assert.deepEqual(render(search, empty), {items: [], status: 'no_match'});
  const hit = {items: [sourceRecord]};
  assert.deepEqual(render(search, hit), hit);
  assert.deepEqual(render(get, {item: null}), {item: null});
});
