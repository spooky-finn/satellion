import assert from 'node:assert/strict'
import { test } from 'node:test'
import {
  isConformingNamespaces,
  isValidNamespaces,
  isValidNamespacesEvent,
  isValidNamespacesRequest,
} from '@walletconnect/utils'
import { load_walletconnect_vm } from './helpers/walletconnect-vm.mjs'
import * as policy from '../src/routes/ethereum/walletconnect/policy.ts'
import { ConnectedApp, Proposal, pairing_topic } from '../src/walletconnect/protocol.ts'

const address = '0x0000000000000000000000000000000000000001'
const settings = {
  chains: [{ id: 1, name: 'Ethereum' }],
  methods: [
    'personal_sign',
    'eth_signTypedData_v4',
    'eth_sendTransaction',
    'wallet_switchEthereumChain',
  ],
}

async function propose(requiredNamespaces = {}, optionalNamespaces = {}) {
  return new Proposal(
    {
      id: 1,
      verifyContext: { verified: { validation: 'VALID', origin: 'https://example.test' } },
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
    policy,
  )
}

const other_chains = ['eip155:8453', 'eip155:11155111'] // Base and Sepolia
const signing = { methods: ['personal_sign'], events: ['accountsChanged'] }

test('qualified and unqualified Ethereum proposals approve one mainnet account', async () => {
  for (const required of [
    { 'eip155:1': signing },
    { eip155: { chains: ['eip155:1'], ...signing } },
  ]) {
    const { namespaces, chains } = await propose(required)
    assert.equal(isValidNamespaces(namespaces, 'approve()'), null)
    assert.equal(isConformingNamespaces(required, namespaces, 'approve()'), null)
    assert.deepEqual(chains, [{ id: 1, ...signing }])
    assert.deepEqual(namespaces, {
      eip155: { chains: ['eip155:1'], accounts: [`eip155:1:${address}`], ...signing },
    })
    for (const chain of other_chains) {
      assert.equal(isValidNamespacesRequest(namespaces, chain, 'personal_sign'), false)
      assert.equal(isValidNamespacesEvent(namespaces, chain, 'accountsChanged'), false)
    }
  }
})

test('required Base or Sepolia rejects the whole proposal; neither alone is enough when optional', async () => {
  for (const chain of other_chains) {
    const qualified = { [chain]: signing }
    await assert.rejects(propose({ 'eip155:1': signing, ...qualified }), /mainnet/)
    await assert.rejects(propose({ eip155: { chains: ['eip155:1', chain], ...signing } }), /mainnet/)
    await assert.rejects(propose({}, qualified), /mainnet/)
    await assert.rejects(propose({}, { eip155: { chains: [chain], ...signing } }), /mainnet/)
  }
})

test('optional-only proposals can grant mainnet without the other requested chains', async () => {
  const { chains, namespaces } = await propose({}, {
    eip155: { chains: [...other_chains, 'eip155:1'], ...signing },
  })
  assert.deepEqual(chains, [{ id: 1, ...signing }])
  assert.deepEqual(namespaces.eip155.chains, ['eip155:1'])
})

test('optional methods and events merge only when requested on mainnet', async () => {
  const required = {
    eip155: { chains: ['eip155:1'], methods: ['personal_sign'], events: [] },
  }
  const { namespaces, chains } = await propose(required, {
    eip155: {
      chains: ['eip155:1', ...other_chains],
      methods: ['personal_sign', 'wallet_switchEthereumChain', 'unknownMethod'],
      events: ['unknownEvent'],
    },
    'eip155:8453': {
      methods: ['eth_sendTransaction'],
      events: ['accountsChanged'],
    },
    'eip155:11155111': {
      methods: ['eth_signTypedData_v4'],
      events: ['chainChanged'],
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
  ])
  assert.deepEqual(namespaces, {
    eip155: {
      accounts: [`eip155:1:${address}`],
      chains: ['eip155:1'],
      methods: chains[0].methods,
      events: [],
    },
  })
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

test('the relay cannot expand the permissions reviewed by the wallet', async () => {
  const proposal = await propose({ 'eip155:1': signing })
  const namespaces = proposal.namespaces
  namespaces.eip155.methods.push('eth_sendTransaction')
  assert.throws(() => proposal.grant_for({ namespaces }), /permissions changed/)
  assert.deepEqual(proposal.chains, [{ id: 1, ...signing }])
})

test('a verified grant cannot transfer its trust to another request origin', async () => {
  const { namespaces, chains } = await propose({ 'eip155:1': signing })
  const topic = 'a'.repeat(64)
  const origin = 'https://verified.example'
  const expiry = Math.floor(Date.now() / 1000) + 60
  const metadata = { name: 'Example', url: 'https://metadata.example' }
  const app = ConnectedApp.restore(
    { topic, address, origin, sdk_verified_origin: origin, chains, expires_at: expiry },
    { topic, expiry, namespaces, peer: { metadata } },
    policy,
  )
  const request = verified => app.request_peer({ verifyContext: { verified } }, metadata)
  assert.equal(request({ validation: 'VALID', origin }).verified, true)
  assert.deepEqual(request({ validation: 'UNKNOWN', origin }), {
    name: metadata.name, origin, verified: false,
  })
  assert.throws(() => request({ validation: 'VALID', origin: metadata.url }), /domain changed/)
  assert.throws(() => request({ validation: 'INVALID', origin }), /flagged/)
  assert.throws(() => request({ validation: 'VALID', origin, isScam: true }), /flagged/)
})

test('pairing requires a single unambiguous v2 link and a live deadline', () => {
  const topic = 'b'.repeat(64)
  const key = 'c'.repeat(64)
  const link = `wc:${topic}@2?relay-protocol=irn&symKey=${key}`
  const expiry = Math.floor(Date.now() / 1000) + 60
  assert.equal(pairing_topic(`${link}&expiryTimestamp=${expiry}`), topic)
  for (const suffix of [
    `symKey=${key}`, 'relay-protocol=irn', 'expiryTimestamp=1',
    `expiryTimestamp=${expiry}&expiryTimestamp=${expiry}`,
  ]) assert.throws(() => pairing_topic(`${link}&${suffix}`), /fresh WalletConnect/)
})

test('only same-chain switches reach review and redelivery does not repeat chainChanged', async t => {

  const responses = []
  const events = []
  const topic = 'session'
  const expiry = Math.floor(Date.now() / 1000) + 60
  const peer = { name: 'Example', url: 'https://example.test' }
  let { namespaces, chains } = await propose({
    'eip155:1': {
      methods: ['wallet_switchEthereumChain'],
      events: ['chainChanged'],
    },

  })
  const relay = {
    ready: Promise.resolve(),
    session: () => ({ topic, namespaces, expiry, peer: { metadata: peer } }),
    close: async () => {},
    respondSessionRequest: async ({ response }) => responses.push(response),
    emitSessionEvent: async ({ chainId, event }) => {
      assert.ok(isValidNamespacesEvent(namespaces, chainId, event.name))
      events.push([chainId, event.name, event.data])
    },
  }
  const { vm, commands } = await load_walletconnect_vm(t, () => relay)
  t.after(() => vm.reset(false))
  commands.walletconnectSettings = async () => ({
    status: 'ok',
    data: { ...settings, saved: [{ topic, address, chains, expires_at: expiry, origin: peer.url }] },
  })
  await vm.activate(address)
  const prepared = []
  commands.walletconnectPrepare = async request => {
    prepared.push(request)
    return { status: 'ok', data: { title: 'Switch network', fields: [] } }
  }
  commands.walletconnectApprove = async () => ({
    status: 'ok',
    data: { kind: 'chain_switched', chain: 1 },
  })
  const switch_to = id => ({
    id,
    topic,
    params: {
      chainId: 'eip155:1',
      request: {
        method: 'wallet_switchEthereumChain',
        params: [{ chainId: `0x${id.toString(16)}` }],
      },
    },
  })
  for (const chain of [8453, 11155111]) {
    await vm.on_request(relay, switch_to(chain), expiry)
    assert.equal(responses.at(-1).error.code, 4100)
    assert.equal(vm.request, undefined)
  }
  assert.deepEqual(prepared, [])
  await vm.on_request(relay, switch_to(1), expiry)
  await vm.decide_request(true)
  await vm.on_request(relay, switch_to(1), expiry)
  assert.equal(prepared.length, 1)
  const success = { id: 1, jsonrpc: '2.0', result: null }
  assert.deepEqual(responses.slice(2), [success, success])
  assert.deepEqual(events, [['eip155:1', 'chainChanged', '0x1']])

  const without_event = await propose({
    'eip155:1': { methods: ['wallet_switchEthereumChain'], events: [] },
  })
  await vm.reset(false)
  chains = without_event.chains
  namespaces = without_event.namespaces
  await vm.activate(address)
  await vm.on_request(relay, { ...switch_to(1), id: 2 }, expiry)
  await vm.decide_request(true)
  assert.deepEqual(responses.at(-1), { ...success, id: 2 })
  assert.equal(events.length, 1)
})

test('expired sessions release proposal capacity and approved SDK expiry reaches Rust', async t => {
  const peer = { name: 'dApp', url: 'https://unverified.test' }
  const expiry = Math.floor(Date.now() / 1000) + 3600
  const topic = 'a'.repeat(64)
  const pairingTopic = 'b'.repeat(64)
  const { namespaces, chains } = await propose({ 'eip155:1': signing })
  const saved = Array.from({ length: 16 }, (_, id) => ({
    topic: String(id), address, chains, expires_at: expiry - 3590,
  }))
  let handlers
  const relay = {
    ready: Promise.resolve(),
    async pair() {},
    async close() {},
    approveSession: async ({ namespaces }) => ({ topic, expiry, namespaces }),
    rejectSession: async () => {},
    session: topic => ({ topic, expiry, namespaces, peer: { metadata: peer } }),
  }
  const { vm, commands } = await load_walletconnect_vm(t, (_, callbacks) => {
    handlers = callbacks
    return relay
  })
  t.after(() => vm.reset(false))
  t.mock.timers.enable({ apis: ['Date'], now: Date.now() })
  commands.walletconnectSettings = async () => ({ status: 'ok', data: { ...settings, saved } })
  await vm.show(address)
  assert.equal(vm.sessions.length, 16)
  t.mock.timers.tick(11_000)
  vm.uri = `wc:${pairingTopic}@2?relay-protocol=irn&symKey=${'c'.repeat(64)}`
  await vm.connect()
  const grants = []
  commands.walletconnectAuthorize = async grant => {
    grants.push(grant)
    return { status: 'ok', data: null }
  }
  handlers.proposal(relay, {
    id: 3,
    verifyContext: { verified: { validation: 'VALID', origin: 'https://verified.test' } },
    params: {
      pairingTopic,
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
      origin: 'https://verified.test',
      sdk_verified_origin: 'https://verified.test',
      chains: [{ id: 1, methods: ['personal_sign'], events: [] }],
    },
  ])
  assert.deepEqual(
    vm.sessions.map(s => [s.topic, s.expires_at]),
    [[topic, expiry]],
  )
})
