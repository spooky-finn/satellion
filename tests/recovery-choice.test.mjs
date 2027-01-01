import assert from 'node:assert/strict'
import { test } from 'node:test'
import { createServer } from 'vite'

async function setup(t, mode) {
  const vite = await createServer({
    logLevel: 'error',
    server: { middlewareMode: true, ws: false, hmr: false, watch: null },
  })
  t.after(() => vite.close())
  const { CreateFlow } = await vite.ssrLoadModule(
    '/src/routes/wallet/create/create_flow.svelte.ts',
  )
  const { commands } = await vite.ssrLoadModule('/src/bindings/index.ts')
  const calls = []
  commands.createWallet = async (...args) => {
    calls.push(args)
    return { status: 'ok', data: true }
  }
  const flow = new CreateFlow(() => ['fixture'], () => {})
  flow.mode = mode
  flow.words = Array(12).fill('fixture')
  flow.mnemonic.set_mnemonic([...flow.words])
  flow.mnemonic.wallet_name = 'fixture'
  const fields = flow.mnemonic.passphrase_store
  fields.passphrase = fields.repeat_passphrase = 'test vault password'
  return { vite, flow, fields, calls }
}

for (const [mode, kind] of [
  ['passphrase', 'Generation'],
  ['import', 'Import'],
]) {
  test(`${kind} shows two required options without a default`, async t => {
    const { vite, flow, fields } = await setup(t, mode)
    const { render } = await vite.ssrLoadModule('svelte/server')
    const { default: Form } = await vite.ssrLoadModule(
      '/src/routes/wallet/create/WalletCredentials.svelte',
    )
    const form = () => render(Form, { props: { flow, home: () => {} } }).body
    const initial = form()
    const options = initial.match(/<input [^>]*type="radio"[^>]*>/g)
    assert.equal(options.length, 2)
    for (const option of options) {
      assert.match(option, /\brequired\b/)
      assert.doesNotMatch(option, /\bchecked\b/)
    }
    assert.match(initial, /<button [^>]*disabled/)
    fields.choose_recovery('WordsOnly')
    assert.doesNotMatch(form(), /Repeat BIP39 passphrase|<button [^>]*disabled/)
    fields.choose_recovery('WithPassphrase')
    assert.match(form(), /Repeat BIP39 passphrase/)
    assert.match(form(), /<button [^>]*disabled/)
  })

  test(`${kind} requires a choice even on direct submission`, async t => {
    const { flow, fields, calls } = await setup(t, mode)
    assert.equal(fields.is_passphrase_matched, false)
    assert.equal(fields.is_mismatch, false)
    await flow.save()
    assert.equal(calls.length, 0)
    fields.choose_recovery('WordsOnly')
    assert.equal(fields.is_passphrase_matched, true)
    await flow.save()
    assert.equal(calls.length, 1)
    assert.equal(calls[0][2], 'WordsOnly')
    assert.equal(calls[0][4], kind)
  })

  test(`${kind} requires a distinct, confirmed, exact BIP39 passphrase`, async t => {
    const { flow, fields, calls } = await setup(t, mode)
    fields.choose_recovery('WithPassphrase')
    await flow.save()
    fields.recovery = fields.repeat_recovery = fields.passphrase
    await flow.save()
    fields.recovery = ' exact value '
    fields.repeat_recovery = 'exact value'
    await flow.save()
    assert.equal(calls.length, 0)
    fields.repeat_recovery = fields.recovery
    await flow.save()
    assert.equal(calls.length, 1)
    assert.deepEqual(calls[0][2], { WithPassphrase: ' exact value ' })
    assert.equal(calls[0][4], kind)
  })
}

test('switching methods discards hidden secrets and leaving resets the choice', async t => {
  const { flow, fields, calls } = await setup(t, 'import')
  fields.choose_recovery('WithPassphrase')
  fields.recovery = fields.repeat_recovery = 'example'
  fields.choose_recovery('WordsOnly')
  assert.equal(fields.recovery, '')
  assert.equal(fields.repeat_recovery, '')
  fields.choose_recovery('WithPassphrase')
  await flow.save()
  assert.equal(calls.length, 0)
  fields.recovery = fields.repeat_recovery = 'another example'
  flow.clearSecrets()
  assert.equal(fields.recovery_method, null)
  assert.equal(fields.recovery, '')
  assert.equal(fields.repeat_recovery, '')
  assert.equal(fields.passphrase, '')
})
