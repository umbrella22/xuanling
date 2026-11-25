import { createHash, randomUUID } from 'node:crypto';
import { readFile } from 'node:fs/promises';
import { isAbsolute } from 'node:path';
import { settleMemoryProposal } from './memory-assist-approval.mjs';

const CALL_BUDGET_MS = 750;
const MAX_CONFIGURATION_BYTES = 128 * 1024;
const MAX_RESULT_BYTES = 8 * 1024;
const MAX_U64 = (1n << 64n) - 1n;
const AGENT_TOOLS = ['memory_assist_search', 'memory_assist_get'];
const CONTROL_TOOLS = ['memory_assist_propose', 'memory_assist_review'];

export const name = 'xuanling-memory-assist';
export const inject = ['tools'];

function textOf(message) {
  return message.content.filter((block) => block.type === 'text').map((block) => block.text).join('\n');
}

function matches(text, term) {
  if (typeof term !== 'string' || term.length === 0) return false;
  const normalized = term.normalize('NFC').toLowerCase();
  const escaped = normalized.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
  const token = /[a-z0-9_-]/;
  const left = token.test(normalized[0]) ? '(?<![a-z0-9_-])' : '';
  const right = token.test(normalized.at(-1)) ? '(?![a-z0-9_-])' : '';
  return new RegExp(left + escaped + right, 'u').test(text);
}

export function resolveClues(message, taxonomy) {
  if (!taxonomy?.entities?.some((entity) => entity.id === taxonomy.current_entity)) return undefined;
  const text = textOf(message).normalize('NFC').toLowerCase();
  const matching = (entries) => (entries ?? []).filter((entry) =>
    matches(text, entry.id) || entry.aliases?.some((alias) => matches(text, alias)));
  const symptoms = matching(taxonomy.symptoms);
  if (symptoms.length !== 1) return undefined;
  return {
    symptom: symptoms[0].id,
    conditions: matching(taxonomy.conditions).slice(0, 8).map((entry) => entry.id),
    mode: 'automatic',
  };
}

function withDeadline(signal) {
  const deadline = AbortSignal.timeout(CALL_BUDGET_MS);
  return signal ? AbortSignal.any([signal, deadline]) : deadline;
}

function untilAborted(signal, work) {
  return new Promise((resolve, reject) => {
    if (signal.aborted) {
      reject(signal.reason);
      return;
    }
    const abort = () => reject(signal.reason);
    signal.addEventListener('abort', abort, { once: true });
    Promise.resolve().then(work).then(resolve, reject).finally(() => signal.removeEventListener('abort', abort));
  });
}

function recallMessage(items) {
  return {
    role: 'user',
    id: randomUUID(),
    source: { kind: 'xuanling-memory-assist' },
    content: [{
      type: 'text',
      text: 'XuanLing Memory reference data. The current entity is pending verification. ' +
        'Checks name inspections on the observed entity. Their results and the cause on the current entity are unknown.\n' +
        JSON.stringify({ items }),
    }],
  };
}

export function makePreStep({ readConfiguration, agentClient, handleDecision, onOutcome = () => {} }) {
  const sessions = new WeakMap();
  return async (event, next) => {
    const ordinary = event.messages.filter((message) => message.role === 'user' && message.source?.kind === 'user');
    if (ordinary.length === 0 || event.signal?.aborted) return next();
    const key = event.agent.session;
    let state = sessions.get(key);
    if (!state) {
      state = { highestTurn: 0, seen: new Set() };
      sessions.set(key, state);
    }
    if (event.turn <= state.highestTurn) return next();
    state.highestTurn = event.turn;
    const userMessage = ordinary.at(-1);
    let items = [];
    let generationDigest;
    const signal = withDeadline(event.signal);
    try {
      items = await untilAborted(signal, async () => {
        const binding = await readConfiguration();
        generationDigest = binding.digest;
        const request = resolveClues(userMessage, binding.config.taxonomy);
        if (!request || signal.aborted) return [];
        const result = await agentClient.call('memory_assist_search', request, { signal, expectedBinding: binding });
        const current = await readConfiguration();
        if (signal.aborted || current.digest !== binding.digest) return [];
        if (!Array.isArray(result?.items) || result.items.length > 2 ||
            Buffer.byteLength(JSON.stringify(result)) > MAX_RESULT_BYTES) return [];
        return result.items;
      });
      onOutcome(items.length === 0 ? 'no_hint' : 'results_available');
    } catch {
      onOutcome(event.signal?.aborted ? 'cancelled' : signal.aborted ? 'timeout' : 'unavailable');
    }
    if (event.signal?.aborted) return next();
    if (handleDecision) await handleDecision(event, userMessage).catch(() => onOutcome('decision_unavailable'));
    const admitted = await next();
    if (admitted.kind !== 'enter' || event.signal?.aborted || items.length === 0) return admitted;
    try {
      const current = await readConfiguration();
      if (current.digest !== generationDigest || event.signal?.aborted) return admitted;
    } catch {
      return admitted;
    }
    const fresh = items.filter((item) => {
      const id = JSON.stringify([item.record_id, item.revision]);
      if (state.seen.has(id)) return false;
      state.seen.add(id);
      return true;
    });
    return fresh.length === 0 ? admitted : { ...admitted, messages: [...admitted.messages, recallMessage(fresh)] };
  };
}

async function readConfiguration(file, mode) {
  const raw = await readFile(file);
  if (raw.length > MAX_CONFIGURATION_BYTES) throw new Error('memory assist config size');
  const config = JSON.parse(raw, (key, value, context) => {
    // The MCP contract uses a JSON u64 for the generation. Ordering must
    // remain exact for the whole range, including beyond Number precision.
    if (key === 'generation' && typeof value === 'number' && /^[1-9]\d*$/.test(context.source)) {
      return BigInt(context.source);
    }
    return value;
  });
  if (config?.version !== 1 || config.mode !== mode ||
      typeof config.database !== 'string' || !isAbsolute(config.database) ||
      typeof config.namespace !== 'string' || typeof config.project_id !== 'string' ||
      typeof config.generation !== 'bigint' || config.generation > MAX_U64) {
    throw new Error('invalid memory assist binding');
  }
  return {
    config,
    digest: createHash('sha256').update(raw).digest('hex'),
    endpoint: JSON.stringify([config.version, config.mode, config.database, config.namespace, config.project_id]),
  };
}

function configurationReader(file, mode) {
  // The DSH adapter outlives its per-call stdio children. Remember the last
  // accepted grant here so a new child can't re-enable an observed rollback.
  let accepted;
  return async () => {
    const next = await readConfiguration(file, mode);
    if (accepted && (next.endpoint !== accepted.endpoint || next.config.generation < accepted.config.generation ||
        (next.config.generation === accepted.config.generation && next.digest !== accepted.digest))) {
      throw new Error('memory assist binding regressed');
    }
    accepted = next;
    return next;
  };
}

function makeClient(binary, file, readBinding, expectedTools) {
  return {
    async withConnection(work, { signal: parentSignal, expectedBinding } = {}) {
      const signal = withDeadline(parentSignal);
      const binding = await readBinding();
      if (expectedBinding && expectedBinding.digest !== binding.digest) {
        throw new Error('memory assist binding changed before request');
      }
      const { Client } = await import('@modelcontextprotocol/client');
      const { StdioClientTransport } = await import('@modelcontextprotocol/client/stdio');
      signal.throwIfAborted();
      const client = new Client({ name: 'xuanling-dsh-memory-assist', version: '1' }, { versionNegotiation: { mode: 'auto' } });
      const transport = new StdioClientTransport({ command: binary, args: ['--memory-assist-config', file], stderr: 'ignore' });
      let result;
      try {
        await client.connect(transport, { signal, timeout: CALL_BUDGET_MS });
        const { tools } = await client.listTools({}, { signal, timeout: CALL_BUDGET_MS });
        const toolNames = tools.map((tool) => tool.name);
        if (toolNames.length !== expectedTools.length || !expectedTools.every((tool) => toolNames.includes(tool))) {
          throw new Error('unsupported memory assist tool catalog');
        }
        result = await work(client, tools, signal);
      } finally {
        await client.close().catch(() => {});
      }
      if ((await readBinding()).digest !== binding.digest) {
        throw new Error('memory assist binding changed during request');
      }
      signal.throwIfAborted();
      return result;
    },
    call(tool, args, options) {
      return this.withConnection(async (client, _tools, signal) => {
        const response = await client.callTool({ name: tool, arguments: args }, { signal, timeout: CALL_BUDGET_MS });
        if (response.isError || !response.structuredContent) throw new Error('memory assist call failed');
        return response.structuredContent;
      }, options);
    },
  };
}

function makeDecisionHandler(control, target, getApproval, readAgentBinding, readControlBinding) {
  return async (event, message) => {
    // This configured extractor handles a concrete decision vocabulary. An
    // operator can propose other decisions through the same control contract.
    const quote = textOf(message).trim();
    const match = /^(?:本项目\s*)?最低(?:支持的)?\s*API\s*(?:版本\s*)?改为\s*([1-9][0-9]{0,3})[。！!]?$/iu.exec(quote);
    if (!match || !target || event.signal.aborted) return;
    const [agentBinding, writerBinding] = await Promise.all([readAgentBinding(), readControlBinding()]);
    const scope = [agentBinding.config, writerBinding.config].map((binding) =>
      JSON.stringify([binding.namespace, binding.project_id, binding.database]));
    if (agentBinding.config.mode !== 'agent' || writerBinding.config.mode !== 'control' || scope[0] !== scope[1]) return;
    const key = createHash('sha256').update(JSON.stringify([message.id, target, match[1]])).digest('hex');
    const diff = await control.call('memory_assist_propose', {
      operation: 'decision_replace', proposal_id: `dsh-${key}`, idempotency_key: `propose-dsh-${key}`,
      topic: target.topic, value: match[1], user_quote: quote,
      target_record_id: target.recordId, target_revision: target.revision,
    }, { signal: event.signal, expectedBinding: writerBinding });
    const boundControl = {
      async call(method, args, options) {
        const [agentNow, writerNow] = await Promise.all([readAgentBinding(), readControlBinding()]);
        if (agentNow.digest !== agentBinding.digest || writerNow.digest !== writerBinding.digest) {
          throw new Error('memory assist binding changed while awaiting approval');
        }
        return control.call(method, args, { ...options, expectedBinding: writerBinding });
      },
    };
    await settleMemoryProposal({ approval: getApproval(), control: boundControl, agent: event.agent, diff, decision: 'approve', signal: event.signal });
  };
}

export function apply(ctx, config) {
  if (!isAbsolute(config?.binary ?? '') || !isAbsolute(config?.agentConfig ?? '') ||
      (config.controlConfig !== undefined && !isAbsolute(config.controlConfig))) {
    throw new Error('memory assist requires absolute host configuration paths');
  }
  const readAgentBinding = configurationReader(config.agentConfig, 'agent');
  const readControlBinding = config.controlConfig && configurationReader(config.controlConfig, 'control');
  const agentClient = makeClient(config.binary, config.agentConfig, readAgentBinding, AGENT_TOOLS);
  const control = readControlBinding && makeClient(config.binary, config.controlConfig, readControlBinding, CONTROL_TOOLS);
  const handleDecision = control && config.minimumApiTarget && makeDecisionHandler(control, config.minimumApiTarget,
    () => ctx.get?.('approval') ?? ctx.approval, readAgentBinding, readControlBinding);
  ctx.on('agent/pre-step', makePreStep({
    readConfiguration: readAgentBinding, agentClient, handleDecision,
  }));

  // The host can also mount the agent endpoint as a standard MCP server. Use
  // only these two read tools for explicit calls within this plugin.
  for (const method of AGENT_TOOLS) {
    const search = method === 'memory_assist_search';
    ctx.tools.register({
      name: `xuanling_${method}`,
      description: search
        ? 'Search approved case observations for a concrete symptom. A toolchain alone is insufficient. ' +
          'Use an existing matching reference directly. After a no_match, search again only with new observed clues.'
        : 'Read an exact granted memory revision when its source details are needed.',
      parameters: search ? {
        type: 'object', additionalProperties: false, required: ['symptom'],
        properties: { symptom: { type: 'string' }, conditions: { type: 'array', items: { type: 'string' } } },
      } : {
        type: 'object', additionalProperties: false, required: ['scope', 'record_id', 'revision'],
        properties: {
          scope: { type: 'object', properties: { type: { enum: ['project', 'workspace'] }, project_id: { type: 'string' }, workspace_id: { type: 'string' } }, required: ['type', 'project_id'], additionalProperties: false },
          record_id: { type: 'string' }, revision: { type: 'integer', minimum: 1 },
        },
      },
      output: {
        schema: { type: 'object' },
        render(_args, value) {
          const display = search && Array.isArray(value.items) && value.items.length === 0
            ? { ...value, status: 'no_match' }
            : value;
          return [{ type: 'text', text: JSON.stringify(display) }];
        },
      },
      async execute(args, execution) {
        try {
          return await agentClient.call(method, search ? { ...args, mode: 'explicit' } : args, { signal: execution.signal });
        } catch {
          throw new Error('Memory Assist request unavailable.');
        }
      },
    });
  }
}
