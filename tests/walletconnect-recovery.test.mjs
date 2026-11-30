import assert from 'node:assert/strict'
import { test } from 'node:test'
import { load_walletconnect_vm } from './helpers/walletconnect-vm.mjs'

const ok = data => ({ status: 'ok', data })

async function approved_session(t) {
  const { vm, commands } = await load_walletconnect_vm(t)
  const topic = '1'.repeat(64)
  const expiry = Math.floor(Date.now() / 1000) + 120
  const hash = '0x' + 'ab'.repeat(32)
  const calls = { prepares: 0, approvals: 0, responses: [], publications: [], published: [] }
  commands.walletconnectApprove = async () => {
    calls.approvals++
    return ok({ kind: 'submitted', hash })
  }
  commands.walletconnectPrepare = async () => {
    calls.prepares++
    return ok({ title: 'Send ETH', fields: [] })
  }
  commands.walletconnectReject = async () => ok(null)
  commands.walletconnectDisconnect = async () => ok(null)
  commands.walletconnectPublication = async (_topic, _id, _handle, published) => {
    if (published) calls.published.push(_id)
    return ok(null)
  }
  const peer = { name: 'Local dApp', url: 'https://local.example' }
  const relay = {
    online: false,
    session: () => ({ expiry, peer: { metadata: peer } }),
    async respondSessionRequest(params, fingerprint, handle) {
      calls.publications.push({ fingerprint, handle })
      calls.responses.push(params)
      if (!relay.online) throw new Error('offline')
    },
    async disconnect() {},
    async close() {},
  }
  const make_event = id => ({
    topic, id, params: {
      chainId: 'eip155:1',
      request: { method: 'eth_sendTransaction', params: [{ value: '0x1' }] },
    },
  })
  vm.address = '0xabc'
  vm.client = relay
  vm.sessions = [{ topic, name: peer.name, origin: peer.url, verified: false,
    chains: [{ id: 1, methods: ['eth_sendTransaction'], events: [] }] }]
  t.after(() => vm.reset(false))
  await vm.on_request(relay, make_event(1), expiry)
  await vm.decide_request(true)
  return { vm, relay, calls, make_event, expiry, hash, topic }
}

test('a failed relay response is republished with no second approval, releasing the next request', async t => {
  const { vm, relay, calls, make_event, expiry, hash } = await approved_session(t)
  assert.equal(calls.responses.length, 1)
  assert.match(calls.publications[0].handle, /^[a-f0-9]{32}$/)
  assert.deepEqual(calls.published, [])
  relay.online = true
  await new Promise(resolve => setTimeout(resolve, 1250))
  assert.equal(calls.responses.length, 2)
  assert.equal(calls.responses[1].response.result, hash)
  assert.deepEqual(calls.published, ['1'])
  assert.equal(calls.approvals, 1)
  await vm.on_request(relay, make_event(2), expiry)
  assert.equal(calls.prepares, 2)
  assert.equal(vm.request.event.id, 2)
})

test('an original request retry reuses the terminal response, and a new account cannot replay it', async t => {
  const { vm, relay, calls, make_event, expiry, hash } = await approved_session(t)
  relay.online = true
  await vm.on_request(relay, make_event(1), expiry)
  assert.equal(calls.responses.at(-1).response.result, hash)
  assert.equal(calls.responses.length, 2)
  assert.equal(calls.prepares, 1)
  assert.equal(calls.approvals, 1)
  vm.address = '0xdef'
  await vm.on_request(relay, make_event(1), expiry)
  assert.equal(calls.responses.length, 2)
  vm.reset(false)
  await new Promise(resolve => setTimeout(resolve, 1250))
  assert.equal(calls.responses.length, 2)
})

test('a reused ID with different details preserves the original terminal response', async t => {
  const { vm, relay, calls, make_event, expiry } = await approved_session(t)
  relay.online = true
  const altered = make_event(1)
  altered.params.request.params[0].value = '0x2'
  await vm.on_request(relay, altered, expiry)
  assert.equal(calls.responses.length, 2)
  assert.ok(calls.responses.at(-1).response.error)
  await vm.on_request(relay, make_event(1), expiry)
  assert.equal(calls.responses.at(-1).response.result, calls.responses[0].response.result)
  assert.equal(calls.prepares, 1)
  assert.equal(calls.approvals, 1)
})

test('disconnect removes failed responses before the relay comes back', async t => {
  const { vm, relay, calls, topic } = await approved_session(t)
  await vm.disconnect(topic)
  relay.online = true
  await new Promise(resolve => setTimeout(resolve, 1250))
  assert.equal(calls.responses.length, 1)
})
