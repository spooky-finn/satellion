import assert from 'node:assert/strict'
import { test } from 'node:test'
import { WalletKit } from '@reown/walletkit'
import { open_sdk } from '../src/routes/ethereum/walletconnect/relay-sdk.ts'

test('WalletKit startup makes no telemetry request from its configured Core', async t => {
  const attempts = []
  t.mock.method(globalThis, 'fetch', async input => {
    attempts.push(String(input))
    return new Response(null, { status: 204 })
  })

  // Exercise WalletKit's startup telemetry hook on the real Core. Stop before
  // starting its relayer so the fixture requires no sockets or external services.
  const end = new Error('Finished checking Core startup')
  t.mock.method(WalletKit, 'init', async ({ core }) => {
    await core.crypto.init()
    await core.eventClient.init()
    throw end
  })
  await assert.rejects(open_sdk('test-project', {}), error => error === end)
  assert.deepEqual(attempts, [])
})
