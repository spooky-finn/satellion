import assert from 'node:assert/strict'
import { test } from 'node:test'
import {
  isConformingNamespaces,
  isValidNamespaces,
  isValidNamespacesEvent,
  isValidNamespacesRequest,
} from '@walletconnect/utils'
import { load_walletconnect_vm } from './helpers/walletconnect-vm.mjs'
import { build_proposal } from '../src/routes/ethereum/walletconnect/protocol.ts'

const address = '0x0000000000000000000000000000000000000001'
const settings = {
  chains: [{ id: 1 }, { id: 8453 }],
  methods: [
    'personal_sign',
    'eth_sendTransaction',
    'wallet_switchEthereumChain',
  ],
}

function propose(requiredNamespaces = {}, optionalNamespaces = {}) {
  return build_proposal(
    {
      id: 1,
      params: {
        proposer: {
          metadata: { name: 'Example', url: 'https://example.test' },
        },
        requiredNamespaces,
        optionalNamespaces,
      },
    },
    settings,
    address,
  )
}

test('approved namespaces enforce disjoint methods and events in the installed SDK', async () => {
  const required = {
    'eip155:1': { methods: ['personal_sign'], events: [] },
    'eip155:8453': {
      methods: ['eth_sendTransaction'],
      events: ['chainChanged'],
    },
  }
  const { namespaces, chains } = await propose(required)
  assert.equal(isValidNamespaces(namespaces, 'approve()'), null)
  assert.equal(isConformingNamespaces(required, namespaces, 'approve()'), null)
  assert.equal(
    isValidNamespacesRequest(namespaces, 'eip155:8453', 'personal_sign'),
    false,
  )
  assert.equal(
    isValidNamespacesRequest(namespaces, 'eip155:1', 'eth_sendTransaction'),
    false,
  )
  assert.equal(
    isValidNamespacesEvent(namespaces, 'eip155:1', 'chainChanged'),
    false,
  )
  assert.equal(
    isValidNamespacesEvent(namespaces, 'eip155:8453', 'chainChanged'),
    true,
  )
  assert.deepEqual(chains, [
    { id: 1, methods: ['personal_sign'], events: [] },
    { id: 8453, methods: ['eth_sendTransaction'], events: ['chainChanged'] },
  ])
})

test('ordinary EVM proposals retain the standard eip155 namespace when scopes match', async () => {
  const required = {
    eip155: {
      chains: ['eip155:1', 'eip155:8453'],
      methods: ['personal_sign'],
      events: [],
    },
  }
  const { namespaces } = await propose(required)
  assert.deepEqual(namespaces.eip155?.accounts, [
    `eip155:1:${address}`,
    `eip155:8453:${address}`,
  ])
  assert.equal(isConformingNamespaces(required, namespaces, 'approve()'), null)
})

test('optional namespaces intersect their own chains and merge only overlapping grants', async () => {
  const required = {
    eip155: { chains: ['eip155:1'], methods: ['personal_sign'], events: [] },
  }
  const { namespaces, chains } = await propose(required, {
    eip155: {
      chains: ['eip155:1', 'eip155:8453', 'eip155:777'],
      methods: ['wallet_switchEthereumChain', 'unknownMethod'],
      events: ['unknownEvent'],
    },
    'eip155:8453': {
      methods: ['eth_sendTransaction'],
      events: ['accountsChanged'],
    },
    'solana:mainnet': { methods: ['solana_signMessage'], events: [] },
  })
  assert.equal(isConformingNamespaces(required, namespaces, 'approve()'), null)
  assert.deepEqual(chains, [
    {
      id: 1,
      methods: ['personal_sign', 'wallet_switchEthereumChain'],
      events: [],
    },
    {
      id: 8453,
      methods: ['wallet_switchEthereumChain', 'eth_sendTransaction'],
      events: ['accountsChanged'],
    },
  ])
})

test('empty proposals and unsupported required permissions are declined', async () => {
  await assert.rejects(propose())
  for (const scope of [
    { 'solana:mainnet': { methods: [], events: [] } },
    { eip155: { chains: ['eip155:1', 'eip155:777'], methods: [], events: [] } },
    {
      eip155: { chains: ['eip155:1'], methods: ['unknownMethod'], events: [] },
    },
    { eip155: { chains: ['eip155:1'], methods: [], events: ['unknownEvent'] } },
    { eip155: { methods: ['personal_sign'], events: [] } },
    { 'eip155:1': { chains: ['eip155:8453'], methods: [], events: [] } },
  ])
    await assert.rejects(propose(scope))
})

test('switch success publishes only events approved on the destination chain', async t => {
  const { vm, commands } = await load_walletconnect_vm(t)
  commands.walletconnectPublication = async () => ({ status: 'ok', data: null })
  const responses = []
  const events = []
  const topic = 'session'
  const { namespaces, chains } = await propose({
    'eip155:1': {
      methods: ['wallet_switchEthereumChain'],
      events: ['chainChanged'],
    },
    'eip155:8453': { methods: ['wallet_switchEthereumChain'], events: [] },
  })
  vm.client = {
    session: () => ({ namespaces }),
    close: async () => {},
    respondSessionRequest: async ({ response }) => responses.push(response),
    emitSessionEvent: async ({ chainId, event }) => {
      assert.ok(isValidNamespacesEvent(namespaces, chainId, event.name))
      events.push([chainId, event.name])
    },
  }
  t.after(() => vm.reset(false))
  vm.sessions = [{ topic, chains }]
  for (const chain of [8453, 1]) {
    commands.walletconnectApprove = async () => ({
      status: 'ok',
      data: { kind: 'chain_switched', chain },
    })
    const event = {
      id: chain,
      topic,
      params: { request: { method: 'wallet_switchEthereumChain' } },
    }
    vm.pending = {
      kind: 'request',
      phase: 'ready',
      event,
      handle: String(chain),
      expires_at: Math.floor(Date.now() / 1000) + 60,
    }
    await vm.decide_request(true)
    assert.equal(vm.error, '')
  }
  assert.deepEqual(
    responses,
    [8453, 1].map(id => ({ id, jsonrpc: '2.0', result: null })),
  )
  assert.deepEqual(events, [['eip155:1', 'chainChanged']])
})

test('expired sessions release proposal capacity and approved SDK expiry reaches Rust', async t => {
  const { vm, commands } = await load_walletconnect_vm(t)
  vm.address = address
  vm.settings = settings
  const peer = { name: 'dApp', url: 'https://unverified.test' }
  const expiry = Math.floor(Date.now() / 1000) + 3600
  const topic = 'a'.repeat(64)
  vm.sessions = Array.from({ length: 16 }, (_, id) => ({
    topic: String(id),
    expires_at: expiry - 7200,
  }))
  vm.pairing = { topic: 'pairing' }
  vm.client = {
    approveSession: async () => ({ topic, expiry }),
    rejectSession: async () => {},
    session: () => ({ topic, expiry }),
  }
  const grants = []
  commands.walletconnectAuthorize = async grant => {
    grants.push(grant)
    return { status: 'ok', data: null }
  }
  await vm.on_proposal(vm.client, {
    id: 3,
    params: {
      pairingTopic: 'pairing',
      proposer: { metadata: peer },
      requiredNamespaces: {
        'eip155:1': { methods: ['personal_sign'], events: [] },
      },
    },
  })
  await vm.decide_proposal(true)
  assert.deepEqual(grants, [
    {
      topic,
      address,
      expires_at: expiry,
      origin: 'https://unverified.test',
      sdk_verified_origin: null,
      chains: [{ id: 1, methods: ['personal_sign'], events: [] }],
    },
  ])
  assert.deepEqual(
    vm.sessions.map(s => [s.topic, s.expires_at]),
    [[topic, expiry]],
  )
})
