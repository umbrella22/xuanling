import { readFile } from 'node:fs/promises'
import { fileURLToPath } from 'node:url'
import { transformWithOxc } from 'vite'

// Node 26 removed --experimental-transform-types; use the same transformer for TS and TSX.
export async function load(url, context, nextLoad) {
  if (!url.startsWith('file:')) return nextLoad(url, context)
  const path = new URL(url).pathname
  if (!path.endsWith('.tsx') && !path.endsWith('.ts')) return nextLoad(url, context)
  const filename = fileURLToPath(url)
  const transformed = await transformWithOxc(await readFile(filename, 'utf8'), filename, {
    lang: path.endsWith('.tsx') ? 'tsx' : 'ts',
    jsx: { runtime: 'automatic' }
  })
  return { format: 'module', source: transformed.code, shortCircuit: true }
}
