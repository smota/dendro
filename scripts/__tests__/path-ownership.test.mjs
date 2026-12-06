import assert from 'node:assert/strict'
import { test } from 'node:test'
import { loadPathOwnership, resolveOwnershipCheck } from '../validate-path-ownership.mjs'

const manifest = loadPathOwnership()
const paths = ['tests/oracles/v080/T04/frozen.json']

test('an opaque OpenRig node ID cannot hide the builder role from the oracle guard', () => {
  const resolved = resolveOwnershipCheck({
    manifest,
    paths,
    env: { OPENRIG_NODE_ID: 'node-1', OPENRIG_SESSION_NAME: 'dev-build@dendro' },
  })

  assert.equal(resolved.seat, 'dev.build')
  assert.equal(resolved.ok, false)
  assert.match(resolved.errors[0], /builder-oracle-guard/)
})

test('a configured role with no ownership rules cannot write an oracle', () => {
  const resolved = resolveOwnershipCheck({ manifest, paths, env: { DENDRO_SEAT: 'unknown-role' } })

  assert.equal(resolved.ok, false)
  assert.match(resolved.errors[0], /unknown seat/)
})
