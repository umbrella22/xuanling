import { readFileSync } from 'node:fs'
import { join } from 'node:path'
import { loadAll } from 'js-yaml'

// pnpm 12 records the package manager and the workspace as separate YAML
// documents. Select the actual project root, never a toolchain or transitive entry.
export function readPnpmLock(packageRoot) {
  const documents = loadAll(readFileSync(join(packageRoot, 'pnpm-lock.yaml'), 'utf8'))
  const projects = documents.map(doc => doc?.importers?.['.']).filter(root => root?.dependencies || root?.devDependencies)
  if (projects.length !== 1) throw new Error('Expected one pnpm workspace root importer')
  return projects[0]
}

export function hasPnpmImporterDependency(root, section, name, specifier) {
  const dependency = root[section]?.[name]
  return dependency?.specifier === specifier && typeof dependency.version === 'string' && dependency.version.split('(')[0] === specifier
}
