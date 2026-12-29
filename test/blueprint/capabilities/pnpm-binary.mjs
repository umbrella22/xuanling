import { existsSync, readFileSync, realpathSync } from 'node:fs'
import { dirname, join } from 'node:path'

// With install scripts disabled pnpm 12 leaves a shell placeholder in bin:pnpm.
// Resolve only an installed platform dependency declared by this exact wrapper;
// never run the placeholder (it can download a binary) or search ancestor projects.
export function installedPnpmBinary(packageRoot) {
  const manifest = JSON.parse(readFileSync(join(packageRoot, 'package.json'), 'utf8'))
  const host = `@pnpm/exe.${process.platform}-${process.arch}`
  const candidates = process.platform === 'linux' ? [host, `${host}-musl`] : [host]
  if (manifest.name !== 'pnpm' || manifest.bin?.pnpm !== 'pnpm') throw new Error('HOST_PNPM_EXECUTABLE_INVALID')
  for (const modules of [join(packageRoot, 'node_modules'), dirname(packageRoot)]) {
    for (const name of candidates) {
      if (manifest.optionalDependencies?.[name] !== manifest.version) continue
      const packagePath = join(modules, name, 'package.json')
      if (!existsSync(packagePath)) continue
      const platform = JSON.parse(readFileSync(packagePath, 'utf8'))
      if (platform.name !== name || platform.version !== manifest.version) throw new Error('HOST_PNPM_EXECUTABLE_INVALID')
      return realpathSync(join(modules, name, process.platform === 'win32' ? 'pnpm.exe' : 'pnpm'))
    }
  }
  throw new Error('HOST_PNPM_UNAVAILABLE')
}
