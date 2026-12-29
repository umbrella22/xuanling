import { fixtureWorkspaces, fixtureTools } from '../runtime-contracts/dsh-fixture.mjs'
/** Real DSH scope and filesystem Skill provider; no model or user profile. */
import test from 'node:test'
import assert from 'node:assert/strict'
import { Context } from '@deepseek-ai/cordis'
import { createScope } from '@deepseek-ai/dsh-scope'
import { BlueprintService } from '../../src/index.ts'
import { mkdtempSync, mkdirSync, writeFileSync, rmSync } from 'node:fs'
import { join } from 'node:path'
import { tmpdir } from 'node:os'
import { pathToFileURL } from 'node:url'
import { SkillRegistry } from '@deepseek-ai/dsh-skill'
import * as filesystem from '@deepseek-ai/dsh-skill-filesystem'

test('review: conversation tools and standalone preset reads see the real scoped global Skill provider', async () => {
  const root = mkdtempSync(join(tmpdir(), 'bp-scoped-skill-'))
  const ctx = new Context()
  let scope,
    acquisitions = 0,
    disposals = 0
  try {
    const project = join(root, 'project')
    mkdirSync(project)
    for (const [base, name] of [
      [join(root, 'agents', 'skills'), 'global-reviewer'],
      [join(project, '.agents', 'skills'), 'project-reviewer']
    ]) {
      mkdirSync(join(base, name), { recursive: true })
      writeFileSync(join(base, name, 'SKILL.md'), `---\nname: ${name}\ndescription: Scoped review\n---\nReview test only.\n`)
    }
    ctx.baseUrl = pathToFileURL(root + '/profile/').href
    ctx.provide('systemPrompt', { tools: () => () => {} })
    fixtureTools(ctx)
    new SkillRegistry(ctx)
    const agent = { session: { id: 'session', header: { cwd: project } } }
    scope = createScope(ctx, agent)
    agent.ctx = scope.ctx
    ctx.provide('agents', { get: id => (id === 'session' ? agent : undefined) })
    ctx.provide('workspaceRegistry', fixtureWorkspaces({ list: () => [{ id: 'ws', title: 'Project', path: project, sessionIds: ['session'] }] }))
    await scope.ctx.plugin(filesystem, { agentsHome: join(root, 'agents'), dshHome: join(root, 'dsh'), watch: false })
    // Public acquireScope returns the provider's actual DSH scope key, not a mocked skills array.
    ctx.provide('agentPresets', {
      acquireScope: async () => {
        acquisitions++
        return {
          key: agent,
          [Symbol.asyncDispose]: async () => {
            disposals++
          }
        }
      }
    })
    await ctx.plugin(BlueprintService, { globalLibraryRoot: join(root, 'library') })
    const implicit = await ctx.blueprint.withSessionWorkspace('session', () => ctx.blueprint.listResources())
    const described = await ctx.blueprint.withSessionWorkspace('session', () => ctx.blueprint.describeBlueprint())
    const standalone = await ctx.blueprint.listResources({ library: { kind: 'workspace', workspaceId: 'ws' } })
    const global = await ctx.blueprint.listResources({ library: { kind: 'global' }, sessionId: 'session' })
    for (const resources of [implicit.resources, described.resourceCatalog, standalone.resources]) {
      assert.ok(resources.some(x => x.id === 'global-reviewer'))
      assert.ok(resources.some(x => x.id === 'project-reviewer'))
    }
    assert.ok(global.resources.some(x => x.id === 'global-reviewer'))
    assert.equal(
      global.resources.some(x => x.id === 'project-reviewer'),
      false
    )
    assert.ok(acquisitions > 0)
    assert.equal(acquisitions, disposals)
  } finally {
    await scope?.dispose()
    await ctx.fiber.dispose()
    rmSync(root, { recursive: true, force: true })
  }
})
