import type { IWalletKit, WalletKitTypes } from '@reown/walletkit'

type Args<M extends keyof IWalletKit> = IWalletKit[M] extends (
  arg: infer A,
) => unknown
  ? A
  : never
type FullSession = Awaited<ReturnType<IWalletKit['approveSession']>>
export type RelaySession = Pick<
  FullSession,
  'topic' | 'expiry' | 'namespaces'
> & {
  peer: { metadata: Pick<FullSession['peer']['metadata'], 'name' | 'url'> }
}

export type Operation =
  | { type: 'init'; project: string }
  | { type: 'pair'; args: Args<'pair'> }
  | { type: 'approve'; args: Args<'approveSession'> }
  | { type: 'reject'; args: Args<'rejectSession'> }
  | { type: 'respond'; args: Args<'respondSessionRequest'> }
  | { type: 'emit'; args: Args<'emitSessionEvent'> }
  | { type: 'disconnect'; topic: string }
  | { type: 'notify' }

export type RelayCommand = Operation & { id: number }
export type RelayMessage =
  | { type: 'ready' }
  | { type: 'ok' | 'error'; id: number }
  | { type: 'approved'; id: number; session: RelaySession }
  | { type: 'proposal'; event: WalletKitTypes.SessionProposal }
  | { type: 'request'; event: WalletKitTypes.SessionRequest; expiry: number }
  | { type: 'session_ended'; topic: string }
  | { type: 'proposal_expired'; id: number }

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

export function valid_session(s: RelaySession) {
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

/** Settle requests the wallet cannot display so WalletKit can advance its queue. */
export async function forward_request(
  relay: Pick<IWalletKit, 'respondSessionRequest'>,
  event: WalletKitTypes.SessionRequest,
  expiry: number,
  post: (message: RelayMessage) => Promise<boolean>,
) {
  if (valid_request(event) && Number.isSafeInteger(expiry)) {
    const { request } = event.params
    let params: unknown
    try {
      params = encode_params(request.params ?? [])
    } catch {
      // Unsupported values cannot be reviewed through the JSON IPC channel.
    }
    if (
      params !== undefined &&
      (await post({
        type: 'request',
        expiry,
        event: {
          ...event,
          params: { ...event.params, request: { ...request, params } },
        },
      }))
    )
      return
  }
  await relay.respondSessionRequest({
    topic: event.topic,
    response: {
      id: event.id,
      jsonrpc: '2.0',
      error: {
        code: -32602,
        message: 'Invalid or oversized request parameters',
      },
    },
  })
}
