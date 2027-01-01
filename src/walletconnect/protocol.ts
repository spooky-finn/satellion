import type { IWalletKit, WalletKitTypes } from '@reown/walletkit'
import type {
  WalletConnectChainGrant,
  WalletConnectGrant,
  WalletConnectSettings,
} from '../bindings/walletconnect'
import type { RelaySession } from './relay/relay-wire'

export type ProposalEvent = WalletKitTypes.SessionProposal
export type RequestEvent = WalletKitTypes.SessionRequest
export type Namespaces = Parameters<
  IWalletKit['approveSession']
>[0]['namespaces']

interface Peer {
  name: string
  origin: string
  verified: boolean
}

export interface Request {
  event: RequestEvent
  peer: Peer
  chain: number
}

export interface RpcError {
  code: number
  message: string
  data?: string
}

/**
 * Extract the topic the wallet expects to see on the next proposal. The link
 * also contains the shared pairing key, so keep the full URI out of the review.
 */
export function pairing_topic(uri: string): string {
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
        Number(expiry) <= Math.floor(Date.now() / 1000)))
  ) {
    throw new Error('Copy a fresh WalletConnect v2 link from the dApp QR code.')
  }
  return match[1]
}

export interface WalletConnectPolicy {
  readonly network: string
  permissions(
    params: ProposalEvent['params'],
    settings: WalletConnectSettings,
  ): WalletConnectChainGrant
  namespaces(address: string, permissions: WalletConnectChainGrant): Namespaces
  chain_grant(
    chains: WalletConnectChainGrant[],
  ): WalletConnectChainGrant | undefined
  matches_grant(
    namespaces: Namespaces,
    grant: Pick<WalletConnectGrant, 'address' | 'chains'>,
  ): boolean
  allows(params: RequestEvent['params']): boolean
}

function dapp_origin(url: string): string {
  try {
    const origin = new URL(url)
    return origin.protocol === 'https:' && !origin.username && !origin.password
      ? origin.origin
      : ''
  } catch {
    return ''
  }
}

function verified_peer(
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

/** The review and the native grant must describe the same permissions, even
 * if the relay changes the namespaces it receives during approval. */
export class Proposal {
  readonly id: number
  readonly peer: Peer
  readonly address: string
  private readonly permissions: WalletConnectChainGrant
  private readonly policy: WalletConnectPolicy

  constructor(
    event: ProposalEvent,
    settings: WalletConnectSettings,
    address: string,
    policy: WalletConnectPolicy,
  ) {
    this.policy = policy
    this.id = event.id
    this.peer = verified_peer(
      event.verifyContext,
      event.params.proposer.metadata,
    )
    if (!this.peer.verified)
      throw new Error('WalletConnect requires a verified HTTPS origin.')
    this.address = address
    this.permissions = policy.permissions(event.params, settings)
  }

  get chains(): WalletConnectChainGrant[] {
    const { id, methods, events } = this.permissions
    return [{ id, methods: [...methods], events: [...events] }]
  }

  get namespaces(): Namespaces {
    return this.policy.namespaces(this.address, this.permissions)
  }

  grant_for(session: RelaySession): WalletConnectGrant {
    if (!this.policy.matches_grant(session.namespaces, this))
      throw new Error('WalletConnect permissions changed.')
    return {
      topic: session.topic,
      address: this.address,
      origin: this.peer.origin,
      sdk_verified_origin: this.peer.verified ? this.peer.origin : null,
      expires_at: session.expiry,
      chains: this.chains,
    }
  }
}

/** A live session can use only the permissions recorded by the wallet. */
export class ConnectedApp implements Peer {
  readonly chain: number
  readonly topic: string
  readonly name: string
  readonly origin: string
  readonly verified: boolean
  readonly expires_at: number
  private readonly methods: ReadonlySet<string>
  private readonly events: ReadonlySet<string>

  private readonly policy: WalletConnectPolicy

  constructor(
    grant: WalletConnectGrant,
    name: string,
    policy: WalletConnectPolicy,
  ) {
    this.policy = policy
    this.topic = grant.topic
    this.name = name.slice(0, 100)
    this.origin = grant.origin ?? 'Unknown domain'
    this.verified = !!grant.origin && grant.sdk_verified_origin === grant.origin
    this.expires_at = grant.expires_at
    const permissions = policy.chain_grant(grant.chains)
    if (!permissions) throw new Error('Unsupported WalletConnect grant.')
    this.chain = permissions.id
    this.methods = new Set(permissions.methods)
    this.events = new Set(permissions.events)
  }

  static saved_for(
    grant: WalletConnectGrant,
    address: string,
    policy: WalletConnectPolicy,
  ) {
    return (
      grant.address.toLowerCase() === address.toLowerCase() &&
      !!policy.chain_grant(grant.chains) &&
      grant.expires_at * 1000 > Date.now()
    )
  }

  /** Neither a saved grant nor a restored SDK session alone authorizes a dApp. */
  static restore(
    grant: WalletConnectGrant,
    session: RelaySession | undefined,
    policy: WalletConnectPolicy,
  ) {
    if (
      !session ||
      session.topic !== grant.topic ||
      !policy.matches_grant(session.namespaces, grant)
    )
      return
    const expires_at = Math.min(grant.expires_at, session.expiry)
    if (expires_at * 1000 <= Date.now()) return
    return new ConnectedApp(
      { ...grant, expires_at },
      session.peer.metadata.name,
      policy,
    )
  }

  get expired() {
    return this.expires_at * 1000 <= Date.now()
  }

  allows(event: RequestEvent) {
    return (
      !this.expired &&
      event.topic === this.topic &&
      this.methods.has(event.params.request.method) &&
      this.policy.allows(event.params)
    )
  }

  allows_event(chain: number, event: string) {
    return chain === this.chain && this.events.has(event)
  }

  request_peer(
    event: RequestEvent,
    metadata: RelaySession['peer']['metadata'],
  ): Peer {
    const peer = verified_peer(event.verifyContext, metadata)
    if (this.verified && peer.verified && this.origin !== peer.origin)
      throw new Error('The verified dApp domain changed.')
    return {
      name: this.name,
      origin: this.origin,
      verified: this.verified && peer.verified,
    }
  }
}
