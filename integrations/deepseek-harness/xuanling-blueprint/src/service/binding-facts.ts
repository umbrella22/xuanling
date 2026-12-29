import { createHash } from 'node:crypto'
import type { ToolsService } from '@deepseek-ai/dsh-tools'
import type { ModelSelection } from '../definition/types.ts'

/** Admission and Attempt binding facts share one canonical digest vocabulary. */
export interface BindingFactInput {
  nodeId: string
  agentRef?: string
  skillRefs?: string[]
  toolsetRefs?: string[]
  toolAllowlist?: string[]
  resourceDigests: Record<string, string>
  effectiveToolNames?: string[]
  toolsetDigest?: string
  modelSelection?: ModelSelection
  outputSchemaRef?: string
}

export interface BindingFacts {
  digests: Record<string, string>
  summary: {
    nodeId: string
    agentRef?: string
    skillRefs: string[]
    toolsetRefs: string[]
    toolAllowlist: string[]
    effectiveToolNames: string[]
    toolsetDigest?: string
    modelSelection?: ModelSelection
    outputSchemaRef?: string
    resourceIds: string[]
  }
}

function ordered(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(ordered)
  if (value !== null && typeof value === 'object') {
    return Object.fromEntries(
      Object.entries(value as Record<string, unknown>)
        .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
        .map(([key, child]) => [key, ordered(child)])
    )
  }
  return value
}

function canonical(value: unknown): string {
  return JSON.stringify(ordered(value))
}

export function bindingDigest(value: unknown): string {
  return createHash('sha256').update(canonical(value)).digest('hex')
}

/** Digest the public Host tool schemas that were actually selected for a
 * node. Tool names alone miss an in-place schema change, while this summary
 * remains limited to registry metadata and never carries invocation data. */
export function toolsetBindingDigest(ctx: { get(service: string): unknown }, names: string[]): string {
  const selected = [...new Set(names)].sort()
  try {
    const tools = ctx.get('tools') as Pick<ToolsService, 'getRegistration'> | undefined
    // The root of a PTC scope lists only run_code. Resolve the already selected
    // business names instead of digesting its model-facing root declarations.
    const schemas = selected.flatMap(name => {
      const tool = tools?.getRegistration(name)
      if (!tool) return []
      return [{ name: tool.name, description: tool.description, parameters: tool.parameters }]
    })
    return bindingDigest(schemas)
  } catch {
    return bindingDigest({ registry: 'unavailable', names: selected })
  }
}

/** Build per-node digests and a redacted summary. Contents never cross this boundary. */
export function buildBindingFacts(input: BindingFactInput): BindingFacts {
  const skillRefs = [...(input.skillRefs ?? [])]
  const toolsetRefs = [...(input.toolsetRefs ?? [])]
  const toolAllowlist = [...(input.toolAllowlist ?? [])].sort()
  const effectiveToolNames = [...(input.effectiveToolNames ?? [])].sort()
  const resourceDigests = Object.fromEntries(Object.entries(input.resourceDigests).sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0)))
  const summary: BindingFacts['summary'] = {
    nodeId: input.nodeId,
    ...(input.agentRef === undefined ? {} : { agentRef: input.agentRef }),
    skillRefs,
    toolsetRefs,
    toolAllowlist,
    effectiveToolNames,
    ...(input.toolsetDigest === undefined ? {} : { toolsetDigest: input.toolsetDigest }),
    ...(input.modelSelection === undefined ? {} : { modelSelection: structuredClone(input.modelSelection) }),
    ...(input.outputSchemaRef === undefined ? {} : { outputSchemaRef: input.outputSchemaRef }),
    resourceIds: Object.keys(resourceDigests)
  }
  const prefix = `node:${input.nodeId}`
  const digests: Record<string, string> = {
    [`${prefix}:agent`]: bindingDigest({
      ref: input.agentRef ?? null,
      digest: input.agentRef === undefined ? null : (resourceDigests[input.agentRef] ?? null)
    }),
    [`${prefix}:skills`]: bindingDigest({ refs: skillRefs, digests: Object.fromEntries(skillRefs.map(ref => [ref, resourceDigests[ref] ?? null])) }),
    [`${prefix}:toolset`]: bindingDigest({ refs: toolsetRefs, effectiveToolNames, digest: input.toolsetDigest ?? null }),
    [`${prefix}:allowlist`]: bindingDigest({ declared: toolAllowlist, effective: effectiveToolNames }),
    [`${prefix}:model`]: bindingDigest(input.modelSelection ?? null),
    [`${prefix}:output-schema`]: bindingDigest({
      ref: input.outputSchemaRef ?? null,
      digest: input.outputSchemaRef === undefined ? null : (resourceDigests[input.outputSchemaRef] ?? null)
    }),
    [`${prefix}:resources`]: bindingDigest(resourceDigests)
  }
  digests[`${prefix}:binding`] = bindingDigest({ summary, digests })
  return { digests, summary }
}

export function aggregateBindingDigests(perNode: Array<Record<string, string>>): Record<string, string> {
  const result: Record<string, string> = {}
  for (const node of perNode) Object.assign(result, node)
  const bindings = Object.fromEntries(
    Object.entries(result)
      .filter(([key]) => key.endsWith(':binding'))
      .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
  )
  result.$aggregate = bindingDigest(bindings)
  return result
}
