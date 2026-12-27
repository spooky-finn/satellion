import type { WalletConnectRequest } from '../../../bindings/walletconnect'
import type { Request } from '../../../walletconnect/protocol'

/** The dApp ID routes the reply. Only the wallet's local handle can approve it. */
export function request_payload(
  { event, chain, peer }: Request,
  session_expiry: number,
  request_expiry: number,
  handle: string,
): WalletConnectRequest {
  const received_at = Math.floor(Date.now() / 1000)
  const expires_at = Math.min(request_expiry, session_expiry)
  if (
    !Number.isInteger(expires_at) ||
    expires_at <= received_at ||
    expires_at > received_at + 7 * 24 * 60 * 60
  )
    throw new Error('The dApp request has an invalid or expired deadline.')

  const { method, params } = event.params.request
  return {
    topic: event.topic,
    id: String(event.id),
    handle,
    chain,
    verified_origin: peer.verified ? peer.origin : null,
    method,
    params_json: serialize_parameters(method, params ?? []),
    expires_at,
  }
}

function serialize_parameters(method: string, params: unknown): string {
  if (
    method === 'eth_signTypedData_v4' &&
    Array.isArray(params) &&
    params.length === 2
  ) {
    const [signer, data] = params
    params = [signer, normalize_typed_data(data)]
  }

  // Converting an already rounded JS number to a string cannot recover its value.
  return JSON.stringify(params, (_, value) => {
    if (typeof value === 'number' && !Number.isSafeInteger(value))
      throw new Error(
        'Request contains a number that cannot be represented exactly.',
      )
    return value
  })
}

type JsonRecord = Record<string, unknown>
function is_record(value: unknown): value is JsonRecord {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
}

// Leave JSON text intact. WalletKit can decode the object form with bigint
// values, which JSON.stringify cannot represent directly.
function normalize_typed_data(data: unknown) {
  if (!is_record(data)) return data
  const { types, primaryType, domain, message } = data
  if (!is_record(types) || typeof primaryType !== 'string') return data

  return {
    ...data,
    domain:
      is_record(domain) && typeof domain.chainId === 'bigint'
        ? { ...domain, chainId: domain.chainId.toString() }
        : domain,
    message: typed_integer_values(message, primaryType, types),
  }
}

function field_types(types: JsonRecord, kind: string) {
  const fields = Object.hasOwn(types, kind) ? types[kind] : undefined
  const kinds = new Map<string, string>()
  if (!Array.isArray(fields)) return kinds
  for (const field of fields) {
    if (
      is_record(field) &&
      typeof field.name === 'string' &&
      typeof field.type === 'string'
    )
      kinds.set(field.name, field.type)
  }
  return kinds
}

/** Only a declared EIP-712 integer can become decimal text without changing the signed value. */
function typed_integer_values(
  value: unknown,
  kind: string,
  types: JsonRecord,
  depth = 0,
): unknown {
  if (depth > 16)
    throw new Error('Typed data exceeds the supported nesting depth.')
  if (typeof value === 'bigint') {
    if (!/^u?int\d+$/.test(kind))
      throw new Error('Unexpected bigint in typed data.')
    return value.toString()
  }
  if (Array.isArray(value)) {
    // Peel off one dimension: uint256[2][] -> uint256[2] -> uint256.
    const element = kind.match(/^(.*)\[\d*\]$/)?.[1] ?? ''
    return value.map(item =>
      typed_integer_values(item, element, types, depth + 1),
    )
  }
  if (!is_record(value)) return value
  const kinds = field_types(types, kind)
  return Object.fromEntries(
    Object.entries(value).map(([name, item]) => [
      name,
      typed_integer_values(item, kinds.get(name) ?? '', types, depth + 1),
    ]),
  )
}
