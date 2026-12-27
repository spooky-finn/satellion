import type { RequestEvent, RpcError } from './protocol'
import type { WalletConnectRelay } from './relay/relay'
import { ChangedRequest } from './relay/relay-wire.ts'
import {
  type PublicationEffect,
  type ResponseContext,
  ResponseDelivery,
} from './response-delivery.ts'

export type { ResponseContext } from './response-delivery.ts'

export const rejected = { code: 4001, message: 'User rejected the request' }
export const expired = { code: -32000, message: 'The dApp request expired.' }

type RequestId = Pick<RequestEvent, 'topic' | 'id'>
export interface ReviewedRequest {
  event: RequestId
  expires_at: number
  handle: string
  fingerprint: string
}

// Rust permits 16 grants with 128 live request IDs each. Protocol errors share this cache.
const cache_limit = 16 * 128

/** WalletKit retains the head of its queue when publication fails. Keep the
 * original terminal reply available even if a dApp reuses its JSON-RPC ID. */
export class WalletConnectResponses {
  private readonly entries = new Map<string, ResponseDelivery>()

  constructor(private readonly wallet: ResponseContext) {}

  clear(topic?: string) {
    for (const entry of this.entries.values()) {
      if (topic === undefined || topic === entry.topic) entry.cancel()
    }
  }

  send_result(
    client: WalletConnectRelay,
    request: ReviewedRequest,
    result: string | null,
    after_publication?: PublicationEffect,
  ) {
    return this.deliver(
      client,
      request.event,
      { result },
      request.expires_at,
      request,
      after_publication,
    )
  }

  async send_error(
    client: WalletConnectRelay,
    event: RequestId,
    error: RpcError,
    expires_at?: number,
    reviewed?: ReviewedRequest,
  ) {
    if (!this.wallet.is_current_relay(client)) return
    const deadline = Math.min(
      expires_at ?? 0,
      client.session(event.topic)?.expiry ?? 0,
    )
    const remaining = deadline * 1000 - Date.now()
    if (remaining > 0 && remaining <= 7 * 86_400_000)
      return this.deliver(client, event, { error }, deadline, reviewed)

    // Without a redelivery window, only send a plain protocol error, never a hash.
    if (reviewed) return
    await client
      .respondSessionRequest({
        topic: event.topic,
        response: { id: event.id, jsonrpc: '2.0', error },
      })
      .catch(() => {})
  }

  /** True when the cache owns this request, even if publication is still pending. */
  async retry(topic: string, id: number, fingerprint: string) {
    const key = `${topic}/${id}`
    const entry = this.entries.get(key)
    if (!entry) return false
    if (entry.expired) {
      entry.cancel()
      return false
    }
    if (entry.conflicts_with(fingerprint)) {
      entry.pause()
      throw new ChangedRequest()
    }
    this.entries.get(`${key}/conflict`)?.cancel()
    await entry.send()
    return true
  }

  private deliver(
    client: WalletConnectRelay,
    { topic, id }: RequestId,
    body: { result: string | null } | { error: RpcError },
    expires_at: number,
    reviewed?: ReviewedRequest,
    after_publication?: PublicationEffect,
  ) {
    const { fingerprint, handle } = reviewed ?? {}
    const key = this.cache_key(topic, id, fingerprint)
    this.entries.get(key)?.cancel()
    if (this.entries.size >= cache_limit) this.evict_oldest()

    const args = { topic, response: { id, jsonrpc: '2.0' as const, ...body } }
    const entry = new ResponseDelivery(
      this.wallet,
      { client, args, fingerprint, handle, expires_at },
      () => this.entries.delete(key),
      after_publication,
    )
    this.entries.set(key, entry)
    return entry.send()
  }

  private cache_key(topic: string, id: number, fingerprint?: string) {
    const key = `${topic}/${id}`
    const original = this.entries.get(key)
    if (!original?.conflicts_with(fingerprint)) return key

    // A conflicting request can need its own retry, but must never replace the reviewed result.
    original.pause()
    return `${key}/conflict`
  }

  private evict_oldest() {
    const entries = [...this.entries.values()]
    const oldest = entries.find(entry => entry.published) ?? entries[0]
    oldest.cancel()
  }
}
