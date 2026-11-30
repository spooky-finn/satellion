import assert from 'node:assert/strict'
import { EventEmitter } from 'node:events'
import { test } from 'node:test'

import { attach_relay } from '../src/routes/ethereum/walletconnect/relay.ts'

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
