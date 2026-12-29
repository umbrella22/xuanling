import assert from 'node:assert/strict'
import test from 'node:test'
import { mkdirSync, mkdtempSync, rmSync, symlinkSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { installedDshInventory, validateInstalledDshTuple } from '../../../../../test/blueprint/capabilities/teamstage-version.mjs'
import { supportsDshVersion, DSH_COMPATIBILITY_RANGE } from '../../../../../test/blueprint/capabilities/dsh-version.mjs'

test('DSH compatibility range includes same-line prereleases with numeric semver ordering', () => {
  assert.equal(DSH_COMPATIBILITY_RANGE, '^0.4.0-rc.1')
  for (const version of ['0.4.0-rc.1', '0.4.0-rc.2', '0.4.0-rc.10', '0.4.0', '0.4.1-alpha.1', '0.4.1']) {
    assert.equal(supportsDshVersion(version), true, version)
  }
  for (const version of [
    '0.2.1-rc.2',
    '0.3.0',
    '0.4.0-alpha.3',
    '0.4.0-rc.0',
    '0.5.0-alpha.1',
    '0.5.0',
    '1.0.0',
    '0.4.0-rc.01',
    '0.4',
    'garbage',
    '',
    ' 0.4.0-rc.1 ',
    null,
    undefined,
    5
  ]) {
    assert.equal(supportsDshVersion(version), false, String(version))
  }
})

test('installed DSH inventory follows live peer links, ignores detached caches and still rejects an active old peer', t => {
  const root = mkdtempSync(join(tmpdir(), 'dsh-inventory-'))
  t.after(() => rmSync(root, { recursive: true, force: true }))
  const modules = join(root, 'node_modules')
  function install(record, name, version) {
    const dir = join(modules, '.pnpm', record, 'node_modules', '@deepseek-ai', name)
    mkdirSync(dir, { recursive: true })
    writeFileSync(join(dir, 'package.json'), JSON.stringify({ name: `@deepseek-ai/${name}`, version }))
    return dir
  }
  const current = install('current', 'dsh', '0.4.0-rc.1')
  const previous = install('old', 'dsh-tools', '0.2.1-rc.2')
  mkdirSync(join(modules, '@deepseek-ai'))
  symlinkSync(current, join(modules, '@deepseek-ai/dsh'), 'junction')
  const tuple = {
    capability_channel: 'rc',
    source_head: 'fixture',
    source_manifest_version: '0.4.0-rc.1',
    packages: { '@deepseek-ai/dsh': { version: '0.4.0-rc.1' }, '@deepseek-ai/dsh-tools': { version: '0.4.0-rc.1' } }
  }
  validateInstalledDshTuple(tuple, installedDshInventory(root))
  symlinkSync(previous, join(current, '../dsh-tools'), 'junction')
  assert.throws(() => validateInstalledDshTuple(tuple, installedDshInventory(root)), { code: 'HOST_DSH_VERSION_MISMATCH' })
})
