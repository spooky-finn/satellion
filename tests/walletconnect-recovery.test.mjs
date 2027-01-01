import assert from 'node:assert/strict'
import { test } from 'node:test'
import { load_walletconnect_vm } from './helpers/walletconnect-vm.mjs'

const ok = data => ({ status: 'ok', data })
const topic = '1'.repeat(64)
const address = `0x${'ab'.repeat(20)}`
const hash = `0x${'ab'.repeat(32)}`
const peer = { name: 'Local dApp', url: 'https://local.example' }

function transaction(id, value = '0x1') {
  return {
    topic,
    id,
    params: {
      chainId: 'eip155:1',
      request: { method: 'eth_sendTransaction', params: [{ value }] },
    },
  }
}

async function session(t) {
  const responses = []
  const relay = {
    online: false,
    ready: Promise.resolve(),
    session: () => ({
      topic, expiry, peer: { metadata: peer },
      namespaces: {
        eip155: {
          chains: ['eip155:1'], accounts: [`eip155:1:${address}`],
          methods: ['eth_sendTransaction'], events: [],
        },
      },
    }),
    async respondSessionRequest({ response }, fingerprint, handle) {
      responses.push({ response, fingerprint, handle })
      if (!relay.online) throw new Error('offline')
    },
    async disconnect() {},
    async close() {},
  }
  const { vm, commands } = await load_walletconnect_vm(t, () => relay)
  t.after(() => vm.reset(false))
  t.mock.timers.enable({ apis: ['Date', 'setTimeout'], now: Date.now() })
  const expiry = Math.floor(Date.now() / 1000) + 120
  const grant = {
    topic,
    address,
    expires_at: expiry - 60,
    origin: peer.url,
    sdk_verified_origin: null,
    chains: [{ id: 1, methods: ['eth_sendTransaction'], events: [] }],
  }
  const prepared = []
  const approvals = []
  const published = []
  commands.walletconnectSettings = async () =>
    ok({
      project_id: 'fixture', saved: [grant],
      chains: [{ id: 1, name: 'Ethereum' }], methods: ['eth_sendTransaction'],
    })
  commands.walletconnectPrepare = async request => {
    prepared.push(request)
    return ok({ title: 'Send ETH', fields: [] })
  }
  commands.walletconnectApprove = async handle => {
    approvals.push(handle)
    return ok({ kind: 'submitted', hash })
  }
  commands.walletconnectReject = async () => ok(null)
  commands.walletconnectDisconnect = async () => ok(null)
  commands.walletconnectPublication = async (...args) => {
    published.push(args)
    return ok(null)
  }
  await vm.activate(address)
  const receive = event => vm.on_request(relay, event, expiry)
  return {
    vm, commands, relay, receive, grant, prepared, approvals, responses, published,
  }
}

async function submitted(t) {
  const fixture = await session(t)
  await fixture.receive(transaction(1))
  await fixture.vm.decide_request(true)
  return fixture
}

test('failed publication retries the same approved response and releases the next request', async t => {
  const { vm, relay, receive, prepared, approvals, responses, published } = await submitted(t)
  const [{ handle }] = prepared
  assert.match(handle, /^[a-f0-9]{32}$/)
  assert.deepEqual(vm.result, { hash })
  assert.deepEqual(published, [])
  relay.online = true
  t.mock.timers.tick(1000)
  await new Promise(setImmediate)
  assert.equal(responses.length, 2)
  assert.deepEqual(responses[1], responses[0])
  assert.equal(responses[1].response.result, hash)
  assert.deepEqual(published, [[topic, '1', handle, true]])
  assert.deepEqual(approvals, [handle])
  await receive(transaction(2))
  assert.equal(prepared.at(-1).id, '2')
  assert.equal(vm.request.method, 'eth_sendTransaction')
  assert.equal(vm.result, undefined)
})

test('redelivery joins a retry in flight and records publication only once', async t => {
  const { vite } = await load_walletconnect_vm(t)
  const { WalletConnectResponses } = await vite.ssrLoadModule('/src/walletconnect/responses.ts')
  t.mock.timers.enable({ apis: ['Date', 'setTimeout'], now: Date.now() })
  const delivery = Promise.withResolvers()
  const send = t.mock.fn(() => delivery.promise)
  send.mock.mockImplementationOnce(async () => { throw new Error('offline') })
  const relay = { session: () => ({}), respondSessionRequest: send }
  const cache = new WalletConnectResponses({ address, error: '', is_current_relay: () => true })
  const request = {
    event: { topic, id: 1 }, expires_at: Math.floor(Date.now() / 1000) + 60,
    handle: 'review', fingerprint: 'original',
  }
  const run = t.mock.fn(async () => {})
  await cache.send_result(relay, request, hash, { run, failure: 'receipt failed' })
  t.mock.timers.tick(1000)
  assert.equal(send.mock.callCount(), 2)
  const duplicate = cache.retry(topic, 1, request.fingerprint)
  delivery.resolve()
  assert.equal(await duplicate, true)
  t.mock.timers.tick(30_000)
  assert.equal(send.mock.callCount(), 2)
  assert.equal(run.mock.callCount(), 1)
})

test('reused IDs cannot replace the approved answer or repeat its publication receipt', async t => {
  const { relay, receive, prepared, approvals, responses, published } = await submitted(t)
  relay.online = true
  await receive(transaction(1, '0x2'))
  assert.ok(responses[1].response.error)
  await receive(transaction(1))
  await receive(transaction(1))
  assert.deepEqual(responses.slice(2), [responses[0], responses[0]])
  assert.equal(prepared.length, 1)
  assert.equal(approvals.length, 1)
  assert.equal(published.length, 1)
})

test('switching accounts retires pending retries and ignores old relay requests', async t => {
  const { vm, relay, receive, responses } = await submitted(t)
  await vm.activate('0xdef')
  relay.online = true
  await receive(transaction(1))
  t.mock.timers.tick(1000)
  assert.deepEqual(vm.sessions, [])
  assert.equal(vm.result, undefined)
  assert.equal(responses.length, 1)
})

test('disconnect cancels failed responses before the relay comes back', async t => {
  const { vm, relay, responses } = await submitted(t)
  await vm.disconnect(topic)
  relay.online = true
  t.mock.timers.tick(1000)
  assert.equal(responses.length, 1)
})

test('disconnect releases a stalled reply and ignores its late publication', async t => {
  const { vm, relay, receive, published } = await session(t)
  const started = Promise.withResolvers()
  const delivery = Promise.withResolvers()
  relay.respondSessionRequest = () => {
    started.resolve()
    return delivery.promise
  }
  await receive(transaction(1))
  const decision = vm.decide_request(true)
  await started.promise
  await vm.disconnect(topic)
  await decision
  assert.equal(vm.busy_approving, false)
  delivery.resolve()
  await new Promise(setImmediate)
  assert.deepEqual(published, [])
})

test('a cancelled preparation cannot replace a newer review', async t => {
  const { vm, commands, relay, receive, prepared, approvals } = await session(t)
  relay.online = true
  const started = Promise.withResolvers()
  const preparation = Promise.withResolvers()
  const prepare = commands.walletconnectPrepare
  commands.walletconnectPrepare = request => {
    started.resolve(request.handle)
    return preparation.promise
  }
  const first = receive(transaction(1))
  const old_handle = await started.promise
  await vm.decide_request(false)
  commands.walletconnectPrepare = prepare
  await receive(transaction(2))
  preparation.resolve(ok({ title: 'Old review', fields: [] }))
  await first
  const current = prepared.at(-1)
  assert.equal(current.id, '2')
  assert.notEqual(current.handle, old_handle)
  assert.equal(vm.request.review.title, 'Send ETH')
  await vm.decide_request(true)
  assert.deepEqual(approvals, [current.handle])
})

test('restored grant expiry bounds review and retries even when the SDK session lasts longer', async t => {
  const { grant, prepared, relay, receive, responses } = await submitted(t)
  assert.equal(prepared[0].expires_at, grant.expires_at)
  relay.online = true
  t.mock.timers.tick(60_000)
  assert.equal(responses.length, 1)
  await receive(transaction(2))
  assert.equal(responses.at(-1).response.error.code, 4100)
  assert.equal(prepared.length, 1)
})

test('expiry during native approval cancels the handle and sends only one terminal reply', async t => {
  const { vm, commands, receive, prepared, responses } = await session(t)
  const approval = Promise.withResolvers()
  const rejected = []
  commands.walletconnectApprove = () => approval.promise
  commands.walletconnectReject = async handle => {
    rejected.push(handle)
    return ok(null)
  }
  await receive(transaction(1))
  const decision = vm.decide_request(true)
  t.mock.timers.tick(60_000)
  await new Promise(setImmediate)
  assert.deepEqual(rejected, [prepared[0].handle])
  assert.equal(vm.request, undefined)
  assert.equal(vm.busy_approving, true)
  assert.deepEqual(responses, [])
  approval.reject(new Error('Handle expired'))
  await decision
  assert.equal(vm.busy_approving, false)
  assert.equal(responses.length, 1)
  assert.equal(responses[0].response.error.message, 'The dApp request expired.')
})

test('a late broadcast warning stays with the approving account after a switch', async t => {
  const { vm, commands, receive, responses } = await session(t)
  const approval = Promise.withResolvers()
  commands.walletconnectApprove = () => approval.promise
  await receive(transaction(1))
  const decision = vm.decide_request(true)
  await vm.activate('0xdef')
  approval.resolve(ok({ kind: 'broadcast_uncertain', hash, message: 'Check the transaction.' }))
  await decision
  assert.equal(vm.error, '')
  assert.deepEqual(vm.uncertain_broadcasts, [])
  assert.deepEqual(responses, [])
  await vm.activate(address)
  assert.deepEqual(vm.uncertain_broadcasts, [{ address, chain: 1, hash }])
})

test('uncertain broadcasts keep their warning and retry the hash as an error, not a receipt', async t => {
  const { vm, commands, relay, receive, responses, published } = await session(t)
  const message = 'Check the transaction before retrying.'
  commands.walletconnectApprove = async () => ok({ kind: 'broadcast_uncertain', hash, message })
  await receive(transaction(1))
  await vm.decide_request(true)
  assert.equal(vm.error, message)
  assert.deepEqual(vm.uncertain_broadcasts, [{ address, chain: 1, hash }])
  relay.online = true
  await receive(transaction(1))
  assert.deepEqual(responses[1], responses[0])
  assert.equal(responses[1].response.error.data, hash)
  assert.deepEqual(published, [])
  await vm.reset(false)
  await vm.activate('0xdef')
  assert.deepEqual(vm.uncertain_broadcasts, [])
  await vm.activate(address)
  assert.equal(vm.uncertain_broadcasts[0].hash, hash)
})

test('connected dApps surface pre-review rejection reasons without preparing a request', async t => {
  const { vm, relay, receive, prepared, responses, grant } = await session(t)
  relay.online = true
  for (const id of [8453, 11155111]) {
    const wrong_network = transaction(id)
    wrong_network.params.chainId = `eip155:${id}`
    await receive(wrong_network)
    assert.equal(vm.open, true)
    assert.equal(vm.error, 'Request is outside the approved session')
    assert.equal(responses.at(-1).response.error.code, 4100)
  }

  vm.close()
  await vm.on_request(relay, { topic, id: 3 }, grant.expires_at)
  assert.equal(vm.open, true)
  assert.equal(vm.error, 'Invalid or oversized request parameters')
  assert.equal(responses.at(-1).response.error.code, -32602)
  assert.deepEqual(prepared, [])
})

test('a stalled restore retires the relay and allows a fresh attempt', async t => {
  const { vm, relay } = await session(t)
  await vm.reset(false)
  const closed = []
  relay.close = async notify => closed.push(notify)
  relay.ready = new Promise(() => {})
  const activation = vm.show(address)
  await new Promise(setImmediate)
  assert.equal(vm.restoring, true)
  t.mock.timers.tick(45_000)
  await activation
  assert.deepEqual(closed, [false])
  assert.equal(vm.restoring, false)
  assert.ok(vm.error)

  relay.ready = Promise.resolve()
  await vm.show(address)
  assert.equal(vm.sessions[0].topic, topic)
  assert.equal(vm.error, '')
})

test('a discarded Ethereum model cannot reactivate the wallet after lock', async t => {
  const { vite, commands } = await load_walletconnect_vm(t)
  const { Wallet } = await vite.ssrLoadModule('/src/view_model/wallet.svelte.ts')
  const wallet = new Wallet()
  const account = Promise.withResolvers()
  const { commands: eth } = await vite.ssrLoadModule('/src/bindings/eth.ts')
  eth.ethereumAccountInfo = () => account.promise
  eth.getWalletBalance = async () => ok({ wei: '0', tokens: [] })
  commands.walletconnectSettings = async () => ok({ saved: [] })
  wallet.eth.account_selector.init([{ index: 1 }], 1)
  const loading = wallet.eth.load_active_account()
  wallet.reset()
  account.resolve(ok({ index: 1, address }))
  await loading
  assert.equal(wallet.walletconnect.address, '')

  wallet.eth.account_selector.init([{ index: 1 }], 1)
  await wallet.eth.load_active_account()
  assert.equal(wallet.walletconnect.address, address)
})

test('disconnect all preserves the retry path until native removal succeeds', async t => {
  const { vm, commands } = await session(t)
  commands.walletconnectDisconnectAll = async () => ok(false)
  await vm.disconnect_all()
  assert.equal(vm.sessions.length, 1)
  commands.walletconnectDisconnectAll = async () => ({ status: 'error', error: 'storage failure' })
  await vm.disconnect_all()
  assert.match(vm.error, /Retry Disconnect all/)
  assert.equal(vm.sessions.length, 1)
  commands.walletconnectDisconnectAll = async () => ok(true)
  await vm.disconnect_all()
  assert.equal(vm.sessions.length, 0)
})
