import { ToolsService } from '@deepseek-ai/dsh-tools'
import { NativeToolRegistry } from '@deepseek-ai/dsh-tool-registry-native'
import { PtcToolRegistry } from '@deepseek-ai/dsh-tool-registry-ptc'
import PersistedSessionData from '@deepseek-ai/dsh-session-data-persisted'
import { Session } from '@deepseek-ai/dsh-session-store'

export function fixtureTools(ctx, mode = 'native') {
  const tools = new ToolsService(ctx)
  if (mode === 'ptc') new PtcToolRegistry(ctx, { name: 'run_code' }).mountRoot()
  else tools.setRoot(new NativeToolRegistry())
  return tools
}

export async function dispatchTool(tools, { name, arguments: args, callId, ...execution }) {
  const { results } = await tools.execute({
    ...execution,
    calls: [{ type: 'tool-call', id: callId, name, arguments: JSON.stringify(args) }]
  })
  return results[0].result
}

export async function fixtureSession(ctx, id, meta) {
  if (!ctx.get('sessionData')) await ctx.plugin(PersistedSessionData)
  const data = await ctx.sessionData.create(id, meta)
  return Session.fromData(data, { mode: 'create' })
}

/** Fixtures describe physical directories, but expose only the DSH 0.4 workspace surface. */
export function fixtureWorkspaces({ list }) {
  const roots = new Map()
  return {
    list() {
      return list().map(({ path, id, ...row }, index) => {
        const defaultEnvironmentId = `environment-${index}`
        roots.set(defaultEnvironmentId, path)
        return { ...row, id: id ?? `workspace-${index}`, defaultEnvironmentId }
      })
    },
    environments: { mainDirectory: id => roots.get(id) }
  }
}
