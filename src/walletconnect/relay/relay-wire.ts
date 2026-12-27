import type { IWalletKit, WalletKitTypes } from '@reown/walletkit'

export type Args<M extends keyof IWalletKit> = IWalletKit[M] extends (
  arg: infer A,
) => unknown
  ? A
  : never
export type Respond = (
  args: Args<'respondSessionRequest'>,
  fingerprint?: string,
  handle?: string,
) => Promise<void>
export class ChangedRequest extends Error {
  constructor() {
    super('The dApp reused a request ID with different details.')
  }
}

type FullSession = Awaited<ReturnType<IWalletKit['approveSession']>>
export type RelaySession = Pick<
  FullSession,
  'topic' | 'expiry' | 'namespaces'
> & {
  peer: { metadata: Pick<FullSession['peer']['metadata'], 'name' | 'url'> }
}

/** Provided by the isolated entry point, never by an IPC caller. */
export interface RelayProfile {
  readonly description: string
  accepts(namespaces: RelaySession['namespaces']): boolean
}

export type Operation =
  | {
      type: 'init'
      project: string
      // Only Rust supplies these on the native-to-SDK hop.
      storage?: Record<string, unknown>
      topics?: string[]
    }
  | { type: 'pair'; args: Args<'pair'> }
  | { type: 'approve'; args: Args<'approveSession'> }
  | { type: 'reject'; args: Args<'rejectSession'> }
  | {
      type: 'respond'
      args: Args<'respondSessionRequest'>
      fingerprint?: string
      handle?: string
    }
  | { type: 'emit'; args: Args<'emitSessionEvent'> }
  | { type: 'disconnect'; topic: string }
  | { type: 'notify' }

export type RelayCommand = Operation & { id: number }
export type RelayStage =
  | 'relay_message'
  | 'verify_started'
  | 'verify_finished'
  | 'sdk_request'

export type RelayReply =
  | { type: 'ok' | 'error' | 'changed_request'; id: number }
  | { type: 'started'; id: number; sessions: RelaySession[] }
  | {
      type: 'approved'
      id: number
      session: RelaySession
      // Rust consumes the checkpoint; the main WebView gets only the summary.
      storage?: Record<string, unknown>
    }

export type RelayEvent =
  | { type: 'diagnostic'; stage: RelayStage }
  | { type: 'proposal'; event: WalletKitTypes.SessionProposal }
  | { type: 'request'; event: WalletKitTypes.SessionRequest; expiry: number }
  | { type: 'invalid_request'; topic: string; id: number; expiry: number }
  | { type: 'session_ended'; topic: string }
  | { type: 'proposal_expired'; id: number }

export type RelayMessage = { type: 'ready' } | RelayReply | RelayEvent
export type PostMessage = (message: RelayMessage) => Promise<boolean>

export interface Transport {
  open(receive: (message: RelayMessage) => void): Promise<void>
  send(command: RelayCommand): Promise<void>
  dispose(): Promise<void>
}

const object = (v: unknown): v is Record<string, unknown> =>
  v !== null && typeof v === 'object' && !Array.isArray(v)
const strings = (v: unknown) =>
  Array.isArray(v) && v.every(item => typeof item === 'string')
const topic = (v: unknown) => typeof v === 'string' && /^[0-9a-f]{64}$/i.test(v)
function namespaces(v: unknown, accounts: boolean) {
  return (
    object(v) &&
    Object.values(v).every(
      ns =>
        object(ns) &&
        strings(ns.methods) &&
        strings(ns.events) &&
        (ns.chains === undefined || strings(ns.chains)) &&
        (!accounts || strings(ns.accounts)),
    )
  )
}
const metadata = (v: unknown) =>
  object(v) && typeof v.name === 'string' && typeof v.url === 'string'
function verify(v: unknown) {
  if (v === undefined) return true // WalletKit may omit Verify on unverified requests.
  if (!object(v) || !object(v.verified)) return false
  const { origin, validation, isScam } = v.verified
  return (
    typeof origin === 'string' &&
    ['VALID', 'INVALID', 'UNKNOWN'].some(x => x === validation) &&
    (isScam === undefined || typeof isScam === 'boolean')
  )
}

export function valid_session(s: unknown): s is RelaySession {
  return (
    object(s) &&
    topic(s.topic) &&
    Number.isSafeInteger(s.expiry) &&
    object(s.peer) &&
    metadata(s.peer.metadata) &&
    namespaces(s.namespaces, true)
  )
}
export function valid_proposal(e: WalletKitTypes.SessionProposal) {
  return (
    object(e) &&
    Number.isSafeInteger(e.id) &&
    verify(e.verifyContext) &&
    object(e.params) &&
    topic(e.params.pairingTopic) &&
    object(e.params.proposer) &&
    metadata(e.params.proposer.metadata) &&
    namespaces(e.params.requiredNamespaces, false) &&
    (e.params.optionalNamespaces === undefined ||
      namespaces(e.params.optionalNamespaces, false))
  )
}
export function valid_request(e: WalletKitTypes.SessionRequest) {
  return (
    object(e) &&
    Number.isSafeInteger(e.id) &&
    topic(e.topic) &&
    verify(e.verifyContext) &&
    object(e.params) &&
    typeof e.params.chainId === 'string' &&
    object(e.params.request) &&
    typeof e.params.request.method === 'string'
  )
}

// JSON IPC cannot carry bigint. Tag every container, so a dApp's literal array
// or object can never masquerade as a tagged value during decoding.
export function encode_params(v: unknown, depth = 0): unknown {
  if (depth > 64) throw new Error('Request is too deeply nested.')
  if (
    v === null ||
    typeof v === 'boolean' ||
    typeof v === 'string' ||
    Number.isFinite(v)
  )
    return v
  if (typeof v === 'bigint') {
    const decimal = v.toString()
    if (decimal.replace(/^-/, '').length > 80)
      throw new Error('Integer exceeds the supported range.')
    return ['bigint', decimal]
  }
  if (Array.isArray(v))
    return ['array', v.map(item => encode_params(item, depth + 1))]
  if (object(v))
    return [
      'object',
      Object.entries(v).map(([k, item]) => [k, encode_params(item, depth + 1)]),
    ]
  throw new Error('Unsupported request value.')
}
/** Compute in both realms so the response is bound to what the user reviewed. */
export async function request_fingerprint(
  event: Pick<WalletKitTypes.SessionRequest, 'params' | 'verifyContext'>,
) {
  const { request, chainId } = event.params
  const verify = event.verifyContext?.verified
  const identity = JSON.stringify([
    chainId,
    request.method,
    encode_params(request.params ?? []),
    verify?.origin,
    verify?.validation,
    verify?.isScam ?? false,
  ])
  const digest = await crypto.subtle.digest(
    'SHA-256',
    new TextEncoder().encode(identity),
  )
  return Array.from(new Uint8Array(digest), byte =>
    byte.toString(16).padStart(2, '0'),
  ).join('')
}

export function decode_params(v: unknown, depth = 0): unknown {
  if (depth > 64) throw new Error('Request is too deeply nested.')
  if (
    v === null ||
    typeof v === 'boolean' ||
    typeof v === 'string' ||
    Number.isFinite(v)
  )
    return v
  if (Array.isArray(v) && v.length === 2) {
    const [tag, data] = v
    if (
      tag === 'bigint' &&
      typeof data === 'string' &&
      /^-?[0-9]{1,80}$/.test(data)
    )
      return BigInt(data)
    if (tag === 'array' && Array.isArray(data))
      return data.map(item => decode_params(item, depth + 1))
    if (tag === 'object' && Array.isArray(data)) {
      const result: Record<string, unknown> = Object.create(null)
      for (const entry of data) {
        if (
          !Array.isArray(entry) ||
          entry.length !== 2 ||
          typeof entry[0] !== 'string' ||
          Object.hasOwn(result, entry[0])
        )
          throw new Error('Invalid request object.')
        result[entry[0]] = decode_params(entry[1], depth + 1)
      }
      return result
    }
  }
  throw new Error('Invalid WalletConnect payload.')
}

/** Route unreadable requests to the same response queue as wallet rejections. */
export async function forward_request(
  event: WalletKitTypes.SessionRequest,
  expiry: number,
  post: PostMessage,
) {
  if (
    !topic(event.topic) ||
    !Number.isSafeInteger(event.id) ||
    !Number.isSafeInteger(expiry)
  )
    return
  if (valid_request(event)) {
    try {
      const { request } = event.params
      const params = encode_params(request.params ?? [])
      if (
        await post({
          type: 'request',
          expiry,
          event: {
            ...event,
            params: { ...event.params, request: { ...request, params } },
          },
        })
      )
        return
    } catch {
      // Encoding or IPC failed. Only the original identifiers are needed to reject it.
    }
  }
  await post({
    type: 'invalid_request',
    topic: event.topic,
    id: event.id,
    expiry,
  })
}
