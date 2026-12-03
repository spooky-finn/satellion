import type { IWalletKit, WalletKitTypes } from '@reown/walletkit'
import type {
  WalletConnectChainGrant,
  WalletConnectSettings,
} from '../../../bindings/eth'

export type ProposalEvent = WalletKitTypes.SessionProposal
type Namespaces = Parameters<IWalletKit['approveSession']>[0]['namespaces']

interface Peer {
  name: string
  origin: string
  verified: boolean
}

export interface ConnectedApp extends Peer {
  topic: string
  expires_at: number
  chains: WalletConnectChainGrant[]
}

export interface Proposal {
  id: number
  peer: Peer
  address: string
  namespaces: Namespaces
  chains: WalletConnectChainGrant[]
}

const now = () => Math.floor(Date.now() / 1000)

/**
 * Extract the topic the wallet expects to see on the next proposal. The link
 * also contains the shared pairing key, so keep the full URI out of the review.
 */
export async function pairing_topic(uri: string): Promise<string> {
  const match = /^wc:([a-f0-9]{64})@2\?([^#]+)$/i.exec(uri)
  const query = new URLSearchParams(match?.[2])
  const expiry = query.get('expiryTimestamp')
  // URLSearchParams.get() reads the first value. Reject repeated pairing
  // parameters so the wallet and WalletKit cannot interpret the link differently.
  if (
    !match ||
    query.getAll('symKey').length !== 1 ||
    !/^[a-f0-9]{64}$/i.test(query.get('symKey') ?? '') ||
    query.getAll('relay-protocol').length !== 1 ||
    query.get('relay-protocol') !== 'irn' ||
    (expiry !== null &&
      (query.getAll('expiryTimestamp').length !== 1 ||
        !/^\d+$/.test(expiry) ||
        !Number.isSafeInteger(Number(expiry)) ||
        Number(expiry) <= now()))
  ) {
    throw new Error('Copy a fresh WalletConnect v2 link from the dApp QR code.')
  }
  return match[1]
}

export function chain_number(id: string): number {
  return /^eip155:[1-9]\d*$/.test(id) ? Number(id.slice(7)) : NaN
}

function dapp_origin(url: string): string {
  try {
    const origin = new URL(url)
    return origin.protocol === 'https:' || origin.protocol === 'http:'
      ? origin.origin
      : ''
  } catch {
    return ''
  }
}

export function verified_peer(
  context: ProposalEvent['verifyContext'],
  metadata: { name: string; url: string },
): Peer {
  const verification = context?.verified
  if (verification?.isScam || verification?.validation === 'INVALID') {
    throw new Error('WalletConnect flagged this dApp domain.')
  }

  // The dApp supplies its own metadata URL. It can label an unverified peer,
  // but only WalletConnect Verify can supply the origin for a verified label.
  const verified_origin = dapp_origin(verification?.origin ?? '')
  return {
    name: metadata.name.slice(0, 100),
    origin: verified_origin || dapp_origin(metadata.url) || 'Unknown domain',
    verified: verification?.validation === 'VALID' && !!verified_origin,
  }
}

/**
 * Negotiate one grant per chain. The proposal screen shows these grants,
 * Rust stores them on approval, and WalletKit receives them as namespaces.
 */
export async function build_proposal(
  event: ProposalEvent,
  settings: WalletConnectSettings,
  address: string,
): Promise<Proposal> {
  const peer = verified_peer(
    event.verifyContext,
    event.params.proposer.metadata,
  )
  const supported_chains = new Set(settings.chains.map(({ id }) => id))
  const allowed_events = ['accountsChanged', 'chainChanged']
  const grants = new Map<number, WalletConnectChainGrant>()
  // Unsupported required permissions prevent pairing. For optional entries,
  // keep the networks, methods, and events that this wallet supports.
  for (const [required, scopes] of [
    [true, event.params.requiredNamespaces],
    [false, event.params.optionalNamespaces ?? {}],
  ] as const) {
    for (const [key, scope] of Object.entries(scopes)) {
      // A key like `eip155:1` names Ethereum directly. The unqualified
      // `eip155` key lists its networks in scope.chains instead.
      const qualified = key.startsWith('eip155:')
      if (key !== 'eip155' && !qualified) {
        if (required)
          throw new Error('The dApp requires an unsupported namespace.')
        continue
      }
      if (qualified && scope.chains?.some(chain => chain !== key))
        throw new Error('The dApp specified conflicting network permissions.')
      const chains = qualified ? [key] : (scope.chains ?? [])
      const methods = scope.methods.filter(method =>
        settings.methods.includes(method),
      )
      const events = scope.events.filter(event =>
        allowed_events.includes(event),
      )
      if (
        required &&
        (!chains.length ||
          methods.length !== scope.methods.length ||
          events.length !== scope.events.length)
      )
        throw new Error('The dApp requires unsupported network permissions.')

      for (const chain of chains) {
        const id = chain_number(chain)
        if (!supported_chains.has(id)) {
          if (required)
            throw new Error('The dApp requires an unsupported network.')
          continue
        }
        // Required and optional entries can overlap on the same network.
        // Merge them here so permissions for Ethereum cannot carry over to Base.
        const grant = grants.get(id) ?? { id, methods: [], events: [] }
        grant.methods = [...new Set([...grant.methods, ...methods])]
        grant.events = [...new Set([...grant.events, ...events])]
        grants.set(id, grant)
      }
    }
  }
  if (!grants.size)
    throw new Error('The dApp did not request a supported EVM network.')

  const chains = [...grants.values()]
  // Keep the standard EVM namespace unless combining its accounts would
  // let WalletKit route a method or event to another chain.
  const same = (a: string[], b: string[]) =>
    a.length === b.length && a.every(item => b.includes(item))
  const first = chains[0]
  const uniform = chains.every(
    grant =>
      same(first.methods, grant.methods) && same(first.events, grant.events),
  )
  const namespaces: Namespaces = {}
  for (const { id, methods, events } of chains) {
    const chain = `eip155:${id}`
    const key = uniform ? 'eip155' : chain
    namespaces[key] ??= {
      accounts: [],
      chains: [],
      methods,
      events,
    }
    const namespace = namespaces[key]
    namespace.accounts.push(`${chain}:${address}`)
    namespace.chains?.push(chain)
  }
  return { id: event.id, peer, address, namespaces, chains }
}
