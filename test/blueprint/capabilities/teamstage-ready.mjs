#!/usr/bin/env node
// Keyless readiness only. The collector never submits a turn or asks a provider for output.
import { mkdtempSync, realpathSync, readFileSync, rmSync } from 'node:fs'
import { join } from 'node:path'
import { tmpdir } from 'node:os'
import { fileURLToPath } from 'node:url'
import { ensure } from './conversation-evidence.mjs'
import { PACKAGE, prepareProfile, bootHost, stopHost, makeGateway } from './conversation-runtime.mjs'
import { prepareLiveTeamFixture } from './teamstage-live-collector.mjs'

const required = ['team_task_create', 'team_task_get', 'team_task_list', 'team_task_update']

async function verify(installMode) {
  const root = mkdtempSync(join(realpathSync(tmpdir()), 'bp-native-team-ready-'))
  const paths = { ready: join(root, 'ready.json'), operatorFacts: join(root, 'operator.json') }
  const steps = []
  let child
  try {
    const profile = await prepareProfile(
      { mode: 'keyless', team: true, installMode },
      { prepare: async () => prepareLiveTeamFixture(root, paths, { model: 'keyless', leadAgentPreset: 'standard' }) },
      root,
      steps
    )
    const boot = bootHost(profile, steps)
    child = boot.child
    const gateway = makeGateway(await boot.ready, [], 'keyless')
    await gateway.authenticate()
    const ready = JSON.parse(readFileSync(paths.ready, 'utf8'))
    ensure(ready.operator_ready && ready.instance_pid === child.pid && ready.observation_only === false, 'TEAM_OPERATOR_MISMATCH')
    ensure(ready.lead_preset === 'standard' && ready.lead_tool_names.includes('write'), 'TEAM_PRESET_MISMATCH')
    ensure(required.every(name => ready.lead_tool_names.includes(name)), 'TEAM_TOOLS_NOT_MOUNTED')
    const ping = await gateway.call('blueprint/ping', {})
    ensure(ping.status === 'ok' && ping.service === PACKAGE, 'TEAM_BLUEPRINT_UNAVAILABLE')
    const address = { kind: 'session', sessionId: ready.sessionId }
    const page = await gateway.call('session/events', { request: { address } })
    const latest = page.records.findLast(record => record.type === 'event' && record.event.type === 'team/mode')
    ensure(latest?.event.data.enabled === true, 'TEAM_MODE_MISSING')
    const facts = JSON.parse(readFileSync(paths.operatorFacts, 'utf8'))
    ensure(facts.sessions.some(s => s.sessionId === ready.sessionId) && facts.sessions.every(s => s.requests.length === 0), 'TEAM_NOT_KEYLESS')
    return { installMode, enabled: true, tools: required, providerCalls: 0, blueprint: ping.status }
  } finally {
    try {
      await stopHost(child)
    } finally {
      rmSync(root, { recursive: true, force: true })
    }
  }
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const results = []
  for (const mode of ['linked', 'cli']) results.push(await verify(mode))
  console.log(JSON.stringify({ passed: true, results }))
}
