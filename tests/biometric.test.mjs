import assert from 'node:assert/strict'
import { test } from 'node:test'
import { createServer } from 'vite'

async function setup(t) {
  const vite = await createServer({
    logLevel: 'error',
    server: { middlewareMode: true, ws: false, hmr: false, watch: null },
  })
  t.after(() => vite.close())
  const { BiometricVM } = await vite.ssrLoadModule(
    '/src/view_model/biometric.svelte.ts',
  )
  const { commands } = await vite.ssrLoadModule('/src/bindings/index.ts')
  const { notifier } = await vite.ssrLoadModule('/src/lib/notifier/index.ts')
  const errors = []
  notifier.err = message => errors.push(message)
  return { vm: new BiometricVM(), commands, errors }
}

test('an unavailable protected keychain skips per-wallet queries and offers manual unlock', async t => {
  const { vm, commands, errors } = await setup(t)
  commands.isBiometricUnlockSupported = async () => ({
    status: 'error',
    error: 'Use the vault password on this build.',
  })
  commands.isBiometricUnlockEnabled = async () => assert.fail('unexpected lookup')
  await vm.load_for(['one', 'two'])
  assert.equal(vm.is_supported, false)
  assert.equal(vm.should_auto_prompt_for('one', true), false)
  assert.equal(vm.notice_for('one'), 'Use the vault password on this build.')
  assert.deepEqual(errors, [])
  vm.reset()
  assert.equal(vm.notice_for('one'), '')
})

test('legacy messages stay inline for the selected wallet and do not enable auto-unlock', async t => {
  const { vm, commands, errors } = await setup(t)
  commands.isBiometricUnlockSupported = async () => ({ status: 'ok', data: true })
  commands.isBiometricUnlockEnabled = async name =>
    name === 'active'
      ? { status: 'ok', data: true }
      : { status: 'error', error: 'Unlock with the vault password.' }
  await vm.load_for(['one', 'two', 'active'])
  assert.deepEqual(errors, [])
  assert.equal(vm.should_auto_prompt_for('one', true), false)
  assert.equal(vm.should_auto_prompt_for('active', true), true)
  assert.equal(vm.notice_for('active'), '')
  assert.equal(vm.notice_for('one'), 'Unlock with the vault password.')
  commands.isBiometricUnlockEnabled = async () => ({ status: 'ok', data: true })
  await vm.refresh('one')
  assert.equal(vm.notice_for('one'), '')
  assert.equal(vm.is_enabled_for('one'), true)
})
