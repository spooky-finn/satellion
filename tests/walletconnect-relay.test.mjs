import assert from 'node:assert/strict'
import { EventEmitter } from 'node:events'
import { test } from 'node:test'

import { request_fingerprint } from '../src/routes/ethereum/walletconnect/relay-wire.ts'
import { attach_relay } from '../src/routes/ethereum/walletconnect/relay-sdk.ts'

test('offline relay retirement detaches SDK listeners and closes the transport', async () => {
  const sign_events = new EventEmitter()
  const lifetime = new AbortController()
  const client = Object.assign(new EventEmitter(), {
    engine: { signClient: { events: sign_events } },
    core: {
      expirer: { has: () => true, get: () => ({ expiry: 120 }) },
      heartbeat: { stop: () => calls.push('heartbeat stopped') },
      relayer: { transportClose: async () => {
        assert.equal(lifetime.signal.aborted, true)
        calls.push('transport closed')
      } },
    },
    pair() {},
    approveSession() {},
    rejectSession() {},
    respondSessionRequest() {},
    disconnectSession() {},
    emitSessionEvent() {},
    getPendingSessionRequests: () => [{ id: 7, topic: 'request topic' }],
    getActiveSessions() {
      assert.fail('offline retirement should not look up sessions')
    },
  })
  const calls = []
  const relay = attach_relay(client, {
    proposal: () => calls.push('proposal'),
    request: (_, __, expiry) => calls.push(expiry),
    proposal_expired: () => calls.push('expired proposal'),
    session_ended: (_, topic) => calls.push(topic),
  }, lifetime)
  // SignClient dispatches its ordinary proposal fallback only with no auth listener.
  assert.equal(client.listenerCount('session_authenticate'), 0)
  sign_events.emit('session_expire', { topic: 'expired session' })
  const request = { id: 7, topic: 'request topic', params: { request: {} } }
  client.emit('session_request', request)
  await relay.close(false)
  sign_events.emit('session_expire', { topic: 'retired session' })
  client.emit('session_request', request)
  assert.deepEqual(calls, [
    'expired session',
    120,
    'heartbeat stopped',
    'transport closed',
  ])
})

test('graceful retirement notifies sessions before revoking relay access', async () => {
  const lifetime = new AbortController()
  const notified = []
  const client = Object.assign(new EventEmitter(), {
    engine: { signClient: { events: new EventEmitter() } },
    core: { heartbeat: { stop() {} }, relayer: { transportClose: async () => {} } },
    pair() {},
    approveSession() {},
    rejectSession() {},
    respondSessionRequest() {},
    emitSessionEvent() {},
    getActiveSessions: () => ({ topic: {} }),
    async disconnectSession({ topic }) {
      lifetime.signal.throwIfAborted()
      notified.push(topic)
    },
  })
  const relay = attach_relay(client, {}, lifetime)
  await relay.close(true)
  assert.deepEqual(notified, ['topic'])
  assert.equal(lifetime.signal.aborted, true)
})

import * as bridge from '../src/routes/ethereum/walletconnect/relay.ts'
import { Worker } from 'node:worker_threads'

function fixture(stage) {
  // A real disposable JS realm. Simulate the SDK's continuation after its
  // online check, or after the provider has started connecting.
  const counts = new Int32Array(new SharedArrayBuffer(12))
  const paused = Promise.withResolvers()
  const worker = new Worker(`
    const {parentPort, workerData} = require('node:worker_threads')
    const counts = new Int32Array(workerData.counts)
    parentPort.on('message', msg => {
      if (msg.type === 'init') {
        if (workerData.stage === 'provider') return parentPort.postMessage('paused')
        parentPort.postMessage({type: 'ok', id: msg.id})
      } else if (msg.type === 'pair') {
        if (workerData.stage === 'connect') Atomics.add(counts, 0, 1)
        parentPort.postMessage('paused')
      } else if (msg.type === 'notify') {
        Atomics.add(counts, 2, 1)
        parentPort.postMessage('paused')
      } else if (msg.type === 'release') {
        Atomics.add(counts, 0, 1)
        Atomics.add(counts, 1, 1)
      }
    })
  `, {eval: true, workerData: {stage, counts: counts.buffer}})
  return {
    counts, paused: paused.promise,
    open(receive) {
      worker.on('message', msg => msg === 'paused' ? paused.resolve() : receive(msg))
      receive({type: 'ready'})
      return Promise.resolve()
    },
    send: async msg => worker.postMessage(msg),
    dispose: () => worker.terminate(),
    release: () => worker.postMessage({type: 'release'}),
  }
}

for (const stage of ['provider', 'connect', 'notify']) {
  test(`offline retirement destroys the realm paused at ${stage}`, async () => {
    assert.equal(typeof bridge.create_relay, 'function', 'relay needs a disposable host')
    const host = fixture(stage)
    const relay = bridge.create_relay('project', {}, host)
    const pending = stage === 'provider' ? relay.ready : await relay.ready.then(() => {
      if (stage === 'notify') return {op: relay.close(true)}
      return {op: relay.pair({uri: 'uri'})}
    })
    const outcome = (pending.op ?? pending).catch(() => {})
    await host.paused
    await relay.close(false)
    host.release()
    await outcome
    assert.deepEqual([...host.counts], [stage === 'connect' ? 1 : 0, 0, stage === 'notify' ? 1 : 0])
    await relay.close(false)
  })
}

import { load_walletconnect_vm } from './helpers/walletconnect-vm.mjs'
import { Core } from '@walletconnect/core'
import { generateKeyPairSync, sign } from 'node:crypto'

test('a failed Verify key fetch retires that context and a fresh link reaches proposal review', async t => {
  const { vm } = await load_walletconnect_vm(t)
  const {publicKey, privateKey} = generateKeyPairSync('ec', {namedCurve: 'P-256'})
  const encoded = obj => Buffer.from(JSON.stringify(obj)).toString('base64url')
  const origin = 'https://example.test'
  const body = encoded({alg:'ES256',typ:'JWT'}) + '.' + encoded({id: 'fixture', exp: 2100000000, origin, isVerified: true, isScam: false})
  const jwt = body + '.' + sign('sha256', Buffer.from(body), {key: privateKey, dsaEncoding: 'ieee-p1363'}).toString('base64url')
  let restored = false
  let time_out
  const real_timeout = global.setTimeout
  t.mock.method(global, 'setTimeout', (fn, ms, ...args) => {
    if (ms === 45_000) time_out = fn
    return real_timeout(fn, ms, ...args)
  })
  t.mock.method(global, 'fetch', async url => {
    assert.match(String(url), /\/public-key$/)
    return Response.json(restored ? {publicKey: publicKey.export({format:'jwk'}), expiresAt:2100000000} : null)
  })
  const topic = 'ab'.repeat(32)
  const uri = 'wc:' + topic + '@2?relay-protocol=irn&symKey=' + '01'.repeat(32)
  const contexts = []
  const proposals = []
  function new_client(handlers) {
    const core = new Core({
      projectId:'fixture', customStoragePrefix: crypto.randomUUID(), logger:'silent', telemetryEnabled:false,
      storage: {async getItem(){}, async setItem(){}, async removeItem(){}, async getKeys(){return []}, async getEntries(){return []}},
    })
    let retired = false
    const client = {ready: Promise.resolve(), async close(notify) {
      assert.equal(notify, false)
      retired = true
    }, async pair() {
      void core.verify.resolve({attestationId: jwt, encryptedId:'fixture'}).then(verify => {
        if (!verify || retired) return
        proposals.push(verify.origin)
        handlers.proposal(client, {id: 10, verifyContext:{verified:{origin:verify.origin,validation:'VALID'}},
          params: {pairingTopic:topic, proposer:{metadata:{name:'Example',url:origin}}, requiredNamespaces: {
            eip155: {chains:['eip155:1'], methods:['personal_sign'], events:[]},
          }, optionalNamespaces:{}}})
      })
    }}
    contexts.push(client)
    return client
  }
  vm.open = true
  vm.address = '0x' + '01'.repeat(20)
  vm.settings = {project_id:'fixture', chains:[{id:1,name:'Ethereum'}],methods:['personal_sign']}
  vm.sessions = [{name:'Previously paired dApp', topic:'cd'.repeat(32)}]
  vm.make_relay = (_, handlers) => new_client(handlers)
  vm.client = new_client({})
  vm.uri = uri
  await vm.connect()
  assert.equal(vm.waiting, true)
  time_out()
  await new Promise(resolve => setImmediate(resolve))
  assert.deepEqual(vm.sessions, [], 'the stalled realm and all its grants must retire')
  assert.match(vm.error, /Previously paired dApp/)
  restored = true
  vm.uri = uri
  await vm.connect()
  for (let i=0; !vm.proposal && i<50; i++) await new Promise(resolve => setImmediate(resolve))
  assert.equal(contexts.length, 2)
  assert.deepEqual(proposals, [origin])
  assert.equal(vm.proposal?.peer.origin, origin)
  await vm.reset(false)
})

import { decode_params, encode_params } from '../src/routes/ethereum/walletconnect/relay-wire.ts'

test('relay IPC preserves bigint and literal tagged-looking JSON through native serialization', () => {
  const inputs = [2n**255n, '123n', ['bigint', '2'], {typedString: 9n}, {'1':'bigint','2':'89'}]
  const [wide, str, array, obj, literal] = decode_params(JSON.parse(JSON.stringify(encode_params(inputs))))
  assert.equal(wide, 2n ** 255n)
  assert.equal(str, '123n')
  assert.deepEqual(array, ['bigint','2'])
  assert.equal(obj.typedString, 9n)
  assert.equal(literal[2], '89')
  assert.throws(() => decode_params(['object', [['x', 'v'], ['x', 2]]]))
})

test('Tor transition waits for teardown, prevents a fresh pairing, and fails closed on teardown error', async t => {
  const {vm} = await load_walletconnect_vm(t)
  const paused = Promise.withResolvers()
  const saved = []
  let closes = []
  vm.client = {close(notify) { closes.push(notify); return paused.promise }}
  const saving = vm.while_relay_offline(async () => saved.push(true))
  assert.deepEqual(closes, [false])
  vm.open = true
  vm.settings = {project_id:'fixture'}
  vm.uri = 'wc:' + 'aa'.repeat(32) + '@2?relay-protocol=irn&symKey=' + 'bb'.repeat(32)
  vm.make_relay = () => assert.fail('paired during offline transition')
  await vm.connect()
  assert.deepEqual(saved, [])
  paused.reject(new Error('destroy failed'))
  await assert.rejects(saving, /destroy failed/)
  assert.deepEqual(saved, [])
  vm.retiring.close = async notify => {closes.push(notify)}
  await vm.while_relay_offline(async () => saved.push(true))
  assert.deepEqual(saved, [true])
  assert.deepEqual(closes, [false, false])
})

test('unreviewable requests reach the wallet response queue with only their session and request IDs', async () => {
  const { forward_request } = await import('../src/routes/ethereum/walletconnect/relay-wire.ts')
  const topic = 'ab'.repeat(32)
  const messages = []
  const expiry = 2_000_000_000
  const post = async message => {
    if (message.type === 'request' && message.event.id === 1) return false
    if (message.type === 'request' && message.event.id === 2) throw new Error('IPC encoding failed')
    messages.push(message)
    return true
  }
  for (const [id, params] of [[1, []], [2, []], [3, [2n ** 300n]], [4, ['hello']]]) {
    await forward_request({ topic, id, params: { chainId: 'eip155:1', request: { method: 'personal_sign', params } } }, expiry, post)
  }
  assert.deepEqual(messages.slice(0, 3), [1, 2, 3].map(id => ({type: 'invalid_request', topic, id, expiry})))
  assert.equal(messages[3].type, 'request')
  assert.equal(messages[3].event.id, 4)
})

test('publication checks the SDK pending request even when a duplicate event was suppressed', async () => {
  const topic = '1'.repeat(64)
  const request = { topic, id: 13, params: { chainId: 'eip155:1', request: {
    method: 'personal_sign', params: ['0x616263'], expiryTimestamp: 1234,
  } } }
  const fingerprint = await request_fingerprint(request)
  let pending = structuredClone(request)
  let online = false
  const published = []
  const client = Object.assign(new EventEmitter(), {
    engine: { signClient: { events: new EventEmitter() } },
    getPendingSessionRequests: () => [pending],
    pair() {}, approveSession() {}, rejectSession() {}, emitSessionEvent() {},
    async respondSessionRequest(params) {
      if (!online) throw new Error('offline')
      published.push(params.response)
    },
  })
  const relay = attach_relay(client, { request() {} }, new AbortController())
  const response = { topic, response: { id: 13, jsonrpc: '2.0', result: 'signature' } }
  client.emit('session_request', request)
  await assert.rejects(relay.respondSessionRequest(response, fingerprint), /offline/)
  // SignClient.setPendingSessionRequest updates the store even when its
  // emittedSessionRequests Set suppresses another callback for this ID.
  pending.params.request.params = ['0x646566']
  online = true
  await assert.rejects(relay.respondSessionRequest(response, fingerprint))
  assert.equal(published.length, 1)
  assert.equal(published[0].result, undefined)
  assert.ok(published[0].error)
  pending = { ...request, topic: '2'.repeat(64) }
  await assert.rejects(relay.respondSessionRequest(response, fingerprint))
  assert.equal(published.length, 1, 'a stale reply cannot settle another session')
  pending = structuredClone(request)
  client.emit('session_request', pending)
  await relay.respondSessionRequest(response, fingerprint)
  assert.deepEqual(published.at(-1), response.response)
})
