import assert from 'node:assert/strict'
import { generateKeyPairSync, sign } from 'node:crypto'
import { EventEmitter } from 'node:events'
import { test } from 'node:test'
import { WalletKit } from '@reown/walletkit'
import { Core } from '@walletconnect/core'

import { WalletConnectRelay } from '../src/walletconnect/relay/relay.ts'
import { relay_profile } from '../src/routes/ethereum/walletconnect/policy.ts'
import { open_sdk, SdkRelay } from '../src/walletconnect/relay/relay-sdk.ts'
import { connection_snapshot, MemoryStorage } from '../src/walletconnect/relay/sdk-storage.ts'
import {
  ChangedRequest,
  decode_params,
  encode_params,
  forward_request,
  request_fingerprint,
} from '../src/walletconnect/relay/relay-wire.ts'
import { load_walletconnect_vm } from './helpers/walletconnect-vm.mjs'

const topic = 'ab'.repeat(32)
const address = '0x' + '01'.repeat(20)
const origin = 'https://example.test'
const uri = `wc:${topic}@2?relay-protocol=irn&symKey=${'01'.repeat(32)}`
const chains = [{ id: 1, methods: ['personal_sign'], events: [] }]
const mainnet = {
  accounts: [`eip155:1:${address}`], chains: ['eip155:1'], methods: ['personal_sign'], events: [],
}
const session = {
  topic,
  expiry: Math.floor(Date.now() / 1000) + 600,
  namespaces: { eip155: mainnet },
  peer: { metadata: { name: 'Example', url: origin } },
}
const grant = { topic, address, expires_at: session.expiry, chains, origin, sdk_verified_origin: origin }
const settings = {
  project_id: 'fixture', chains: [{ id: 1, name: 'Ethereum' }], methods: ['personal_sign'], saved: [grant],
}

const broader_networks = ['eip155:8453', 'eip155:11155111'].flatMap(chain => [
  { eip155: { ...mainnet, chains: ['eip155:1', chain] } },
  { eip155: { ...mainnet, accounts: [...mainnet.accounts, `${chain}:${address}`] } },
  { eip155: mainnet, [chain]: { ...mainnet, chains: [chain], accounts: [`${chain}:${address}`] } },
])

function sdk_client(overrides) {
  return Object.assign(new EventEmitter(), {
    engine: { signClient: { events: new EventEmitter() } },
    core: {
      heartbeat: { stop() {} },
      relayer: Object.assign(new EventEmitter(), { async transportClose() {} }),
    },
  }, overrides)
}

test('offline retirement detaches listeners and stops the SDK without notifying dApps', async () => {
  const calls = []
  const client = sdk_client({
    getPendingSessionRequests: () => [{ id: 7, topic }],
    getActiveSessions: () => assert.fail('offline retirement should not look up sessions'),
  })
  client.core.expirer = { has: () => true, get: () => ({ expiry: 120 }) }
  client.core.heartbeat.stop = () => calls.push('heartbeat stopped')
  client.core.relayer.transportClose = async () => calls.push('transport closed')
  const relay = new SdkRelay(client, new MemoryStorage(relay_profile), async message => {
    calls.push(message)
    return true
  })
  // SignClient dispatches its ordinary proposal fallback only with no auth listener.
  assert.equal(client.listenerCount('session_authenticate'), 0)
  const sign_events = client.engine.signClient.events
  sign_events.emit('session_expire', { topic })
  const params = { chainId: 'eip155:1', request: { method: 'personal_sign', params: ['hello'] } }
  client.emit('session_request', { id: 7, topic, params })
  await relay.close(false)
  assert.deepEqual(calls, [
    { type: 'session_ended', topic },
    { type: 'diagnostic', stage: 'sdk_request' },
    { type: 'request', expiry: 120, event: { id: 7, topic, params: {
      ...params, request: { ...params.request, params: encode_params(['hello']) },
    } } },
    'heartbeat stopped', 'transport closed',
  ])
  assert.deepEqual(client.core.relayer.eventNames(), [])
  assert.deepEqual(client.eventNames(), [])
  assert.deepEqual(sign_events.eventNames(), [])
})

test('graceful retirement notifies sessions before revoking relay access', async () => {
  const steps = []
  const client = sdk_client({
    getActiveSessions: () => ({ [topic]: session }),
    async disconnectSession({ topic }) {
      steps.push(topic)
    },
  })
  client.core.relayer.transportClose = async () => steps.push('closed')
  const sdk = new SdkRelay(client, new MemoryStorage(relay_profile), async message => steps.push(message))
  await sdk.dispatch({ type: 'notify', id: 7 })
  assert.deepEqual(steps, [topic, 'closed', { type: 'ok', id: 7 }])
})

test('failed checkpoint handoff disconnects the newly approved SDK session', async () => {
  const disconnected = []
  const client = sdk_client({
    approveSession: async () => session,
    getActiveSessions: () => ({ [topic]: session }),
    disconnectSession: async ({ topic }) => disconnected.push(topic),
  })
  const sdk = new SdkRelay(client, new MemoryStorage(relay_profile), async message => {
    assert.equal(message.type, 'approved')
    throw new Error('checkpoint rejected')
  })
  const args = { id: 1, namespaces: session.namespaces }
  await assert.rejects(sdk.dispatch({ type: 'approve', id: 2, args }), /checkpoint rejected/)
  assert.deepEqual(disconnected, [topic])
  await sdk.close(false)
})

// Drive each side of the native channel independently, including late replies.
function bridge(handlers = {}, dispose = async () => {}) {
  const sent = []
  let receive
  const relay = new WalletConnectRelay('project', handlers, {
    async open(callback) { receive = callback },
    async send(command) { sent.push(command) },
    dispose,
  })
  receive({ type: 'ready' })
  const reply = message => receive({ id: sent.at(-1).id, ...message })
  return { relay, receive, reply, sent }
}

test('restore installs sessions before replaying early requests and deletions in order', async () => {
  const events = []
  const { relay, receive, reply, sent } = bridge({
    request: (client, event) => events.push([client.session(event.topic), event.params.request.params]),
    invalid_request: (_, __, id) => events.push(id),
    session_ended: (client, topic) => events.push(client.session(topic)),
  })
  receive({ type: 'ready' })
  assert.deepEqual(sent, [{ type: 'init', id: 1, project: 'project' }])
  const { expiry } = session
  const params = { chainId: 'eip155:1', request: { method: 'personal_sign', params: encode_params([7n]) } }
  receive({ type: 'request', event: { topic, id: 1, params }, expiry })
  receive({ type: 'invalid_request', topic, id: 2, expiry })
  receive({ type: 'session_ended', topic })
  assert.deepEqual(events, [])
  reply({ type: 'started', sessions: [session] })
  await relay.ready
  assert.deepEqual(events, [[session, [7n]], 2, undefined])
  assert.equal(relay.session(topic), undefined)
  await relay.close(false)
})

test('initialization requires a complete, unambiguous session list', async () => {
  for (const message of [
    { type: 'ok' },
    { type: 'started', sessions: [session, null] },
    { type: 'started', sessions: [session, session] },
  ]) {
    const { relay, reply } = bridge()
    reply(message)
    await assert.rejects(relay.ready)
    assert.equal(relay.session(topic), undefined)
    await relay.close(false)
  }
})

test('a deletion following approval takes effect before the awaiting caller resumes', async () => {
  const ended = []
  const { relay, receive, reply } = bridge({ session_ended: (_, topic) => ended.push(topic) })
  reply({ type: 'started', sessions: [] })
  await relay.ready
  const approval = relay.approveSession({ id: 1, namespaces: session.namespaces })
  reply({ type: 'approved', session })
  receive({ type: 'session_ended', topic })
  assert.equal(await approval, session)
  assert.equal(relay.session(topic), undefined)
  assert.deepEqual(ended, [topic])
  await relay.close(false)
})

test('startup overflow cannot silently drop a session deletion', async () => {
  const { relay, receive, reply } = bridge()
  for (let id = 0; id < 32; id++)
    receive({ type: 'invalid_request', topic, id, expiry: session.expiry })
  receive({ type: 'session_ended', topic })
  reply({ type: 'started', sessions: [session] })
  await assert.rejects(relay.ready, /Too many events/)
  assert.equal(relay.session(topic), undefined)
  await relay.close(false)
})

test('offline retirement cancels initialization and retries a failed destruction', async () => {
  let attempts = 0
  const { relay, reply } = bridge({}, async () => {
    if (++attempts === 1) throw new Error('destroy failed')
  })
  const cancelled = assert.rejects(relay.ready, /context closed/)
  await assert.rejects(relay.close(false), /destroy failed/)
  await cancelled
  reply({ type: 'started', sessions: [session] })
  assert.equal(relay.session(topic), undefined)
  await assert.rejects(relay.pair({ uri }), /context closed/)
  await Promise.all([relay.close(false), relay.close(false)])
  assert.equal(attempts, 2)
})

test('offline retirement interrupts pairing and graceful close, disposing only once', async () => {
  let disposals = 0
  const { relay, reply, sent } = bridge({}, async () => { disposals++ })
  reply({ type: 'started', sessions: [session] })
  await relay.ready
  const cancelled = assert.rejects(relay.pair({ uri }), /context closed/)
  const graceful = relay.close(true)
  assert.equal(relay.close(true), graceful)
  await relay.close(false)
  await Promise.all([cancelled, graceful])
  assert.equal(relay.session(topic), undefined)
  assert.deepEqual(sent.map(cmd => cmd.type), ['init', 'pair', 'notify'])
  assert.equal(disposals, 1)
})

test('Base and Sepolia permissions exclude the entire session before Core restores subscriptions', () => {
  for (const namespaces of broader_networks) {
    const storage = {
      'wc@2:client:0.3//session': [{ ...session, namespaces }],
      'wc@2:core:0.3//keychain': { [topic]: 'bb'.repeat(32) },
      'wc@2:core:0.3//subscription': [{ topic, id: 'subscription' }],
    }
    assert.deepEqual(connection_snapshot(storage, [topic], relay_profile), {})
  }
})

test('WalletKit restores only live granted sessions, their keys and related Core records', async t => {
  const pairingTopic = '11'.repeat(32)
  const publicKey = '22'.repeat(32)
  const revoked = '33'.repeat(32)
  const expired = '44'.repeat(32)
  const missing_key = '55'.repeat(32)
  const active = { ...session, pairingTopic, self: { publicKey }, relay: { protocol: 'irn' } }
  const keys = {
    client_ed25519_seed: 'aa'.repeat(32),
    [topic]: 'bb'.repeat(32),
    [pairingTopic]: 'cc'.repeat(32),
    [publicKey]: 'dd'.repeat(32),
  }
  const pairing = { topic: pairingTopic, expiry: session.expiry, relay: active.relay, active: true }
  const subscription = { topic, relay: active.relay, id: 'subscription' }
  const expiration = { target: `topic:${topic}`, expiry: session.expiry }
  const storage = {
    'wc@2:client:0.3//session': [
      active, { ...session, topic: revoked }, { ...session, topic: expired, expiry: 1 },
      { ...session, topic: missing_key }, null,
    ],
    'wc@2:core:0.3//keychain': { ...keys, [revoked]: keys[topic], [expired]: keys[topic] },
    'wc@2:core:0.3//pairing': [pairing, { topic: revoked }],
    'wc@2:core:0.3//subscription': [subscription, { topic: revoked }, { topic: missing_key }],
    'wc@2:core:0.3//expirer': [expiration, { target: 'id:7' }, { target: `topic:${expired}` }],
    'wc@2:client:0.3//request': [{ id: 7, topic }],
  }
  assert.deepEqual(connection_snapshot(storage, [], relay_profile), {})

  const expected = {
    'wc@2:client:0.3//session': [active],
    'wc@2:core:0.3//keychain': keys,
    'wc@2:core:0.3//pairing': [pairing],
    'wc@2:core:0.3//subscription': [subscription],
    'wc@2:core:0.3//expirer': [expiration],
  }
  // Check the input before Core can independently restore subscriptions, not
  // just the filtered checkpoint that comes back out. Keep the socket offline.
  const init = WalletKit.init.bind(WalletKit)
  t.mock.method(WalletKit, 'init', async options => {
    const { core } = options
    for (const key of Object.keys(storage))
      assert.deepEqual(await core.storage.getItem(key), expected[key], key)
    t.mock.method(core.relayer, 'transportOpen', async () => {})
    const client = await init(options)
    t.mock.method(client, 'approveSession', async () => active)
    return client
  })
  const messages = []
  const sdk = await open_sdk({
    type: 'init', id: 1, project: 'fixture', storage, topics: [topic, expired, missing_key],
  }, async message => {
    messages.push(message)
    return true
  }, relay_profile)
  t.after(() => sdk.close(false))
  assert.deepEqual(sdk.sessions(), [session])
  await sdk.dispatch({ type: 'approve', id: 2, args: { id: 1, namespaces: session.namespaces } })
  assert.deepEqual(messages, [{ type: 'approved', id: 2, session, storage: expected }])
})

test('unlock rejects SDK permissions beyond the saved mainnet grant even on a matching topic', async t => {
  let namespaces
  const { vm, commands } = await load_walletconnect_vm(t, () => ({
    ready: Promise.resolve(),
    session: () => ({ ...session, namespaces }),
    async close() {},
  }))
  commands.walletconnectSettings = async () => ({ status: 'ok', data: settings })
  for (namespaces of [
    ...broader_networks,
    {},
    { eip155: { ...mainnet, accounts: [`eip155:1:0x${'02'.repeat(20)}`] } },
    { eip155: { ...mainnet, methods: ['personal_sign', 'eth_sendTransaction'] } },
    { eip155: { ...mainnet, events: ['chainChanged'] } },
  ]) {
    await vm.activate(address)
    assert.equal(vm.error, '')
    assert.deepEqual(vm.sessions, [])
    await vm.reset(false)
  }
})

test('unlock restores saved dApps and manual disconnect revokes the grant first', async t => {
  const steps = []
  const { vm, commands } = await load_walletconnect_vm(t, () => ({
    ready: Promise.resolve(),
    session: id => id === topic ? session : undefined,
    disconnect: async id => steps.push(['disconnect', id]),
  }))
  commands.walletconnectSettings = async () => ({ status: 'ok', data: settings })
  commands.walletconnectDisconnect = async removed => {
    steps.push(['revoke', removed])
    return { status: 'ok' }
  }
  await vm.activate(address)
  assert.equal(vm.sessions.length, 1)
  const [app] = vm.sessions
  assert.equal(app.topic, topic)
  assert.equal(app.origin, origin)
  assert.equal(app.expires_at, session.expiry)
  assert.equal(app.name, 'Example')
  assert.equal(app.verified, true)
  assert.equal(app.allows({ topic, params: { chainId: 'eip155:1', request: { method: 'personal_sign' } } }), true)
  await vm.disconnect(topic)
  assert.deepEqual(vm.sessions, [])
  assert.deepEqual(steps, [['revoke', topic], ['disconnect', topic]])
})

test('a stalled Verify key fetch retires the old relay before restoring and retrying', async t => {
  const { vm, commands } = await load_walletconnect_vm(t, make_relay)
  const { publicKey, privateKey } = generateKeyPairSync('ec', { namedCurve: 'P-256' })
  const encoded = obj => Buffer.from(JSON.stringify(obj)).toString('base64url')
  const body = encoded({ alg: 'ES256', typ: 'JWT' }) + '.' + encoded({
    id: 'fixture', exp: session.expiry, origin, isVerified: true, isScam: false,
  })
  const signature = sign('sha256', Buffer.from(body), { key: privateKey, dsaEncoding: 'ieee-p1363' })
  const attestationId = body + '.' + signature.toString('base64url')
  const closed = Promise.withResolvers()
  const close_modes = []
  let contexts = 0
  let verification
  t.mock.timers.enable({ apis: ['setTimeout'] })
  t.mock.method(global, 'fetch', async () => Response.json(contexts === 1 ? null : {
    publicKey: publicKey.export({ format: 'jwk' }), expiresAt: session.expiry,
  }))
  const saved_topic = 'cd'.repeat(32)
  commands.walletconnectSettings = async () => ({ status: 'ok', data: {
    ...settings, saved: [{ ...grant, topic: saved_topic }],
  } })
  function make_relay(_, handlers) {
    const first = ++contexts === 1
    const core = new Core({
      projectId: 'fixture', customStoragePrefix: crypto.randomUUID(), logger: 'silent', telemetryEnabled: false,
      storage: { async getItem() {}, async setItem() {}, async removeItem() {} },
    })
    const client = {
      ready: Promise.resolve(),
      session: id => id === saved_topic ? { ...session, topic: id } : undefined,
      async close(notify) {
        close_modes.push(notify)
        if (first) await closed.promise
      },
      async pair() {
        verification = core.verify.resolve({ attestationId, encryptedId: 'fixture' }).then(verify => {
          if (!verify) return
          handlers.proposal(client, {
            id: 10, verifyContext: { verified: { origin: verify.origin, validation: 'VALID' } },
            params: {
              pairingTopic: topic, proposer: session.peer,
              requiredNamespaces: { eip155: { chains: ['eip155:1'], methods: ['personal_sign'], events: [] } },
              optionalNamespaces: {},
            },
          })
        })
      },
    }
    return client
  }
  await vm.show(address)
  vm.uri = uri
  await vm.connect()
  assert.equal(vm.waiting, true)
  t.mock.timers.tick(45_000)
  await new Promise(setImmediate)
  assert.equal(contexts, 1)
  assert.ok(close_modes.length && close_modes.every(notify => !notify))
  closed.resolve()
  await new Promise(setImmediate)
  assert.equal(contexts, 2)
  assert.equal(vm.sessions[0]?.topic, saved_topic)
  assert.match(vm.error, /Pairing timed out/)
  vm.uri = uri
  await vm.connect()
  await verification
  await new Promise(setImmediate)
  assert.equal(vm.proposal?.peer.origin, origin)
  await vm.reset(false)
})

test('JSON IPC preserves bigint and literal tagged-looking values', () => {
  const inputs = [2n ** 255n, '123n', ['bigint', '2'], { typedString: 9n }, { 1: 'bigint', 2: '89' }]
  const [wide, str, array, obj, literal] = decode_params(JSON.parse(JSON.stringify(encode_params(inputs))))
  assert.equal(wide, 2n ** 255n)
  assert.equal(str, '123n')
  assert.deepEqual(array, ['bigint', '2'])
  assert.equal(obj.typedString, 9n)
  assert.equal(literal[2], '89')
  assert.throws(() => decode_params(['object', [['x', 'v'], ['x', 2]]]))
})

test('Tor transition blocks pairing and requires successful teardown before saving', async t => {
  const paused = Promise.withResolvers()
  const closes = []
  const open = t.mock.fn(() => ({
    ready: Promise.resolve(),
    session: () => session,
    async close(notify) {
      closes.push(notify)
      if (closes.length === 1) await paused.promise
    },
  }))
  const { vm, commands } = await load_walletconnect_vm(t, open)
  commands.walletconnectSettings = async () => ({ status: 'ok', data: settings })
  await vm.show(address)
  let saves = 0
  const save = async () => { saves++ }
  const saving = vm.while_relay_offline(save)
  await vm.show(address)
  assert.equal(vm.open, false)
  assert.equal(open.mock.callCount(), 1)
  assert.equal(saves, 0)
  paused.reject(new Error('destroy failed'))
  await assert.rejects(saving, /destroy failed/)
  assert.equal(saves, 0)
  await vm.while_relay_offline(save)
  assert.equal(saves, 1)
  assert.deepEqual(closes, [false, false])
})

test('startup releases a previously failed host even if its replacement cannot open', async t => {
  const closes = []
  let opened = false
  const { vm, commands } = await load_walletconnect_vm(t, () => {
    if (opened) throw new Error('host unavailable')
    opened = true
    return {
      ready: Promise.resolve(),
      session: () => session,
      async close(notify) {
        closes.push(notify)
        if (closes.length === 1) throw new Error('destroy failed')
      },
    }
  })
  commands.walletconnectSettings = async () => ({ status: 'ok', data: settings })
  await vm.activate(address)
  await assert.rejects(vm.reset(false), /destroy failed/)
  await vm.activate(address)
  assert.match(vm.error, /Could not load/)
  await vm.reset(false)
  assert.deepEqual(closes, [false, false])
})

test('unreviewable requests reach the response queue with only identifiers and expiry', async () => {
  const messages = []
  const { expiry } = session
  const post = async message => {
    if (message.type === 'request' && message.event.id === 1) return false
    if (message.type === 'request' && message.event.id === 2) throw new Error('IPC encoding failed')
    messages.push(message)
    return true
  }
  for (const [id, params] of [[1, []], [2, []], [3, [2n ** 300n]], [4, ['hello']]]) {
    await forward_request({ topic, id, params: { chainId: 'eip155:1', request: { method: 'personal_sign', params } } }, expiry, post)
  }
  assert.deepEqual(messages.slice(0, 3), [1, 2, 3].map(id => ({ type: 'invalid_request', topic, id, expiry })))
  assert.equal(messages[3].type, 'request')
  assert.equal(messages[3].event.id, 4)
})

test('publication rechecks the SDK pending request even without a duplicate event', async () => {
  const request = { topic, id: 13, params: { chainId: 'eip155:1', request: {
    method: 'personal_sign', params: ['0x616263'], expiryTimestamp: 1234,
  } } }
  const fingerprint = await request_fingerprint(request)
  let pending = structuredClone(request)
  let online = false
  const published = []
  const client = sdk_client({
    getPendingSessionRequests: () => [pending],
    async respondSessionRequest(params) {
      if (!online) throw new Error('offline')
      published.push(params.response)
    },
  })
  const relay = new SdkRelay(client, new MemoryStorage(relay_profile), async () => true)
  const response = { topic, response: { id: 13, jsonrpc: '2.0', result: 'signature' } }
  const publish = () => relay.dispatch({ type: 'respond', id: 1, args: response, fingerprint })
  await assert.rejects(publish(), /offline/)
  // SignClient updates the store even when it suppresses another event for this ID.
  pending.params.request.params = ['0x646566']
  online = true
  await assert.rejects(publish(), ChangedRequest)
  assert.equal(published.length, 1)
  assert.equal(published[0].result, undefined)
  assert.equal(published[0].error.code, -32600)
  pending = { ...request, topic: '2'.repeat(64) }
  await assert.rejects(publish(), ChangedRequest)
  assert.equal(published.length, 1, 'a stale reply cannot settle another session')
  pending = structuredClone(request)
  await publish()
  assert.deepEqual(published.at(-1), response.response)
})
