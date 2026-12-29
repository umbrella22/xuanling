/** DSH 0.4: Team owns the shared task board. The subagent tree owns identity,
 * addressed messages, activations, and cancellation. Never drain a whole tree
 * to settle one Blueprint stage. */
import { randomUUID } from 'node:crypto'
import type { Agent } from '@deepseek-ai/dsh-agent'
import type { ContentBlock } from '@deepseek-ai/dsh-llm'
import { SessionId } from '@deepseek-ai/dsh-session'
import type { SubagentActivation, SubagentRuntime } from '@deepseek-ai/dsh-subagent'

export type TeamTaskAction = 'claim' | 'release' | 'edit' | 'set_dependencies' | 'complete' | 'reopen' | 'reassign' | 'delete'

export interface TeamCreateTaskRequest {
  subject: string
  description: string
  blockedBy?: readonly string[]
  writeScopes?: readonly string[]
}

export interface TeamUpdateTaskRequest {
  taskId: string
  expectedRevision: number
  action: TeamTaskAction
  subject?: string
  description?: string
  blockedBy?: readonly string[]
  writeScopes?: readonly string[]
  owner?: string
}

export interface TeamSpawnTeammateRequest {
  childId?: string
  name: string
  description: string
  prompt: readonly unknown[]
  context: 'fresh' | 'fork'
  provider: string
  signal: AbortSignal
}

export interface TeamSendMessageRequest {
  target: string
  content: readonly unknown[]
  signal: AbortSignal
}

export interface TeamServiceLike {
  isEnabled(agent: Agent): boolean
  createTask(caller: Agent, request: TeamCreateTaskRequest): Promise<Record<string, unknown>>
  getTask(caller: Agent, id: string): Record<string, unknown>
  listTasks(caller: Agent): readonly Record<string, unknown>[]
  updateTask(caller: Agent, request: TeamUpdateTaskRequest): Promise<Record<string, unknown>>
}

export interface TeamHostContext {
  get(key: string): unknown
}

export class TeamCapabilityUnavailableError extends Error {
  override readonly name = 'TeamCapabilityUnavailableError'
  readonly code = 'TEAM_UNAVAILABLE'
  constructor(detail = 'Agent Teams capability is unavailable') {
    super(detail)
  }
}

export class TeamIdentityUnavailableError extends Error {
  override readonly name = 'TeamIdentityUnavailableError'
  readonly code = 'TEAM_IDENTITY_UNAVAILABLE'
  constructor(detail = 'caller is not the exact live Team Lead') {
    super(detail)
  }
}

export function resolveTeamService(ctx: TeamHostContext): TeamServiceLike {
  const board = ctx.get('agentTeams') as Partial<TeamServiceLike> | undefined
  if (
    !board ||
    typeof board.isEnabled !== 'function' ||
    typeof board.createTask !== 'function' ||
    typeof board.getTask !== 'function' ||
    typeof board.listTasks !== 'function' ||
    typeof board.updateTask !== 'function'
  ) {
    throw new TeamCapabilityUnavailableError()
  }
  return board as TeamServiceLike
}

type Tree = Pick<SubagentRuntime, 'rootOf' | 'listDescendants' | 'startActivation' | 'resolveName' | 'sendMessage' | 'interrupt'>
export interface LeadHandle {
  readonly service: TeamServiceLike
  readonly tree: Tree
  readonly agent: Agent
  readonly teamId: string
}

// Cancellation can arrive through another adapter instance. Keep receipts only
// for the exact root Agent and only until its child finishes teardown.
const inflight = new WeakMap<Agent, Map<string, SubagentActivation>>()

export class TeamNativeAdapter {
  constructor(readonly context: TeamHostContext) {}

  private agent(id: string) {
    return (this.context.get('agents') as { get(id: string): Agent | undefined } | undefined)?.get(id)
  }

  lead(agent: Agent): LeadHandle {
    if (!agent.id || this.agent(agent.id) !== agent) throw new TeamIdentityUnavailableError()
    const service = resolveTeamService(this.context)
    const tree = this.context.get('subagents') as Tree | undefined
    if (!tree || typeof tree.rootOf !== 'function') throw new TeamCapabilityUnavailableError()
    try {
      if (tree.rootOf(agent) !== agent || !service.isEnabled(agent)) throw new TeamIdentityUnavailableError()
    } catch {
      throw new TeamIdentityUnavailableError()
    }
    return { service, tree, agent, teamId: agent.id }
  }

  private exactLead(lead: LeadHandle): LeadHandle {
    const current = this.lead(lead.agent)
    if (current.teamId !== lead.teamId) throw new TeamIdentityUnavailableError()
    return current
  }

  async listMembers(lead: LeadHandle, signal?: AbortSignal) {
    const { agent, tree } = this.exactLead(lead)
    const rows = await tree.listDescendants(agent.id, signal)
    this.exactLead(lead)
    return rows
      .filter(row => row.parentId === agent.id && row.depth === 1)
      .map(row => {
        if (row.kind !== 'child') throw new TeamIdentityUnavailableError('cannot inspect direct child')
        return { id: row.id, name: row.path, status: row.activity, mode: row.mode }
      })
  }

  async spawnTeammate(lead: LeadHandle, request: TeamSpawnTeammateRequest) {
    const { agent, tree } = this.exactLead(lead)
    const childId = SessionId(request.childId ?? randomUUID())
    const activation = await tree.startActivation({
      parent: agent,
      childId,
      name: request.name,
      provider: request.provider,
      label: request.description,
      prompt: [...request.prompt] as ContentBlock[],
      signal: request.signal,
      delivery: 'caller'
    })
    if (
      activation?.childId !== childId ||
      activation.name !== request.name ||
      typeof activation.dispose !== 'function' ||
      typeof activation.result?.then !== 'function'
    ) {
      if (typeof activation?.dispose === 'function') await activation.dispose()
      throw new TeamIdentityUnavailableError()
    }
    const active = inflight.get(agent) ?? new Map<string, SubagentActivation>()
    inflight.set(agent, active)
    active.set(childId, activation)
    const release = () => {
      if (active.get(childId) === activation) active.delete(childId)
    }
    void activation.result.then(release, release)
    if (request.signal.aborted) {
      await activation.dispose()
      request.signal.throwIfAborted()
    }
    return { member: { id: childId, name: activation.name, status: this.agent(childId)?.status === 'running' ? 'running' : 'inactive' } }
  }

  async sendMessage(lead: LeadHandle, request: TeamSendMessageRequest) {
    const { agent, tree } = this.exactLead(lead)
    const target = await tree.resolveName(agent, request.target, request.signal)
    this.exactLead(lead)
    return { messageId: await tree.sendMessage(agent, target, [...request.content] as ContentBlock[], { signal: request.signal }) }
  }

  async createTask(lead: LeadHandle, request: TeamCreateTaskRequest): Promise<Record<string, unknown>> {
    const exact = this.exactLead(lead)
    return await exact.service.createTask(exact.agent, request)
  }

  getTask(lead: LeadHandle, taskId: string): Record<string, unknown> {
    const exact = this.exactLead(lead)
    return exact.service.getTask(exact.agent, taskId)
  }

  listTasks(lead: LeadHandle): readonly Record<string, unknown>[] {
    const exact = this.exactLead(lead)
    return exact.service.listTasks(exact.agent)
  }

  async updateTask(lead: LeadHandle, request: TeamUpdateTaskRequest): Promise<Record<string, unknown>> {
    const exact = this.exactLead(lead)
    return await exact.service.updateTask(exact.agent, request)
  }

  async interrupt(lead: LeadHandle, name: string, childId: string) {
    const member = (await this.listMembers(lead)).find(row => row.id === childId && row.name === name)
    if (!member || member.mode !== 'continuable') throw new TeamIdentityUnavailableError('not a direct continuable member')
    const { tree, agent } = this.exactLead(lead)
    tree.interrupt(member.id, { kind: 'ancestor', agent })
    return { previousStatus: member.status }
  }

  async waitForSettlement(lead: LeadHandle, id: string): Promise<void> {
    const { agent } = this.exactLead(lead)
    await inflight.get(agent)?.get(id)?.result
  }

  async drainChildren(lead: LeadHandle, ids: readonly string[]) {
    const { agent } = this.exactLead(lead)
    const roster = await this.listMembers(lead)
    const direct = new Set<string>(roster.filter(row => row.mode === 'continuable').map(row => row.id))
    if (new Set(ids).size !== ids.length || ids.some(id => !id || !direct.has(id))) throw new TeamIdentityUnavailableError()
    await Promise.all(
      ids.map(async id => {
        const receipt = inflight.get(agent)?.get(id)
        if (receipt) await receipt.dispose()
        else {
          const child = this.agent(id)
          if (!child) return
          const { tree } = this.exactLead(lead)
          if (tree.rootOf(child) !== agent || child.session.header.parentSession !== agent.id) throw new TeamIdentityUnavailableError()
          await child.whenIdle()
        }
      })
    )
    const current = await this.listMembers(lead)
    if (ids.some(id => current.find(row => row.id === id)?.status !== 'inactive'))
      throw new TeamIdentityUnavailableError('member still active after cancellation')
  }
}

export function memberSnapshot(member: unknown): {
  memberId: string
  name?: string
  phase: 'provisioning' | 'active' | 'failed' | 'inactive'
  status: string
  sessionId?: string
} {
  if (member === null || typeof member !== 'object' || Array.isArray(member)) {
    throw new TeamIdentityUnavailableError('Team member view is malformed')
  }
  const view = member as Record<string, unknown>
  const memberId = typeof view.id === 'string' ? view.id : ''
  if (memberId.length === 0) throw new TeamIdentityUnavailableError('Team member has no stable session identity')
  const status = typeof view.status === 'string' ? view.status : 'unknown'
  const rawPhase = view.phase
  const phase =
    status === 'provisioning' || status === 'failed' || status === 'inactive'
      ? status
      : status === 'running'
        ? 'active'
        : rawPhase === 'provisioning' || rawPhase === 'failed' || rawPhase === 'active' || rawPhase === 'inactive'
          ? rawPhase
          : (() => {
              throw new TeamIdentityUnavailableError(`Team member ${memberId} has an unrecognized runtime status`)
            })()
  return {
    memberId,
    ...(typeof view.name === 'string' && view.name.length > 0 ? { name: view.name } : {}),
    phase,
    status,
    ...(typeof view.id === 'string' ? { sessionId: view.id } : {})
  }
}
