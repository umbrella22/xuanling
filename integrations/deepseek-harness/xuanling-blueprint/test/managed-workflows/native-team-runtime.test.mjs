import assert from 'node:assert/strict'
import test from 'node:test'
import { createRequire } from 'node:module'
import { mkdirSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { workflowHost, toolResponse } from './public-host-fixture.mjs'
import { agentNode, agentResources, definition, runArgs, SCHEMA } from '../runtime-contracts/agent-fixtures.mjs'

const base = createRequire(import.meta.resolve('@deepseek-ai/dsh-base'))

test('real DSH task board and local activation execute a TeamStage before its durable result is accepted', async t => {
  const h = await workflowHost(t, {
    team: true,
    preset: 'danger-full-access',
    script: [
      toolResponse('team_task_update', { task_id: 'task-1', action: 'claim', expected_revision: 1 }, 'claim'),
      toolResponse('team_task_update', { task_id: 'task-1', action: 'complete', expected_revision: 2 }, 'complete'),
      toolResponse('structured_output', { answer: 42 }, 'capture')
    ]
  })
  for (const name of ['subagent-spawn-in-process', 'tool-subagent-control']) {
    await h.ctx.plugin(await import(base.resolve(`@deepseek-ai/dsh-${name}`)), {})
  }
  const dir = join(h.root, '.xuanling', 'workflows', 'runtime-contracts')
  for (const kind of ['agents', 'schemas']) mkdirSync(join(dir, 'lib', kind), { recursive: true })
  for (const name of ['worker', 'producer']) writeFileSync(join(dir, 'lib', 'agents', `${name}.md`), 'Produce the agreed value')
  writeFileSync(join(dir, 'lib', 'schemas', 'answer.json'), JSON.stringify(SCHEMA))
  const graph = definition(
    [
      agentNode({
        outputSchemaRef: 'answerSchema',
        outputs: { object: 'json' },
        teamStage: {
          task: { subject: 'Report answer', description: 'Answer 42' },
          members: [{ name: 'producer', description: 'Primary producer', agentRef: 'producer', context: 'fresh' }],
          requiredChecks: ['schema']
        }
      })
    ],
    { ...agentResources, producer: { kind: 'agent', path: 'lib/agents/producer.md' }, answerSchema: { kind: 'schema', path: 'lib/schemas/answer.json' } }
  )
  const doc = await h.service.saveDefinition({ blueprintId: graph.id, definitionJson: JSON.stringify(graph), expectedRevision: null })
  const run = await h.service.startSessionRun({ ...runArgs(doc), sessionId: h.caller.id })
  const handle = await h.service.runtimeFor(join(h.root, '.runs'))
  await handle.jobs.get(run.runId)
  const record = await handle.store.get(run.runId)
  assert.equal(
    record.state,
    'succeeded',
    JSON.stringify({
      status: record.state,
      requestCount: h.adapter.requests.length,
      stage: record.teamStage?.recovery,
      attempts: record.attempts.map(a => a.result?.outcome)
    })
  )
  assert.equal(record.teamStage.teamId, h.caller.id)
  assert.equal(h.ctx.agentTeams.getTask(h.caller, record.teamStage.taskId).status, 'completed')
  const [member] = await h.ctx.subagents.listDescendants(h.caller.id)
  assert.equal(member.mode, 'continuable')
  assert.equal(member.id, record.teamStage.members[0].sessionId)
  assert.equal(member.activity, 'inactive')
  assert.equal(h.adapter.requests.length, 3)
})
