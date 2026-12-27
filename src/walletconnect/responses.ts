import type { RequestEvent, RpcError } from './protocol'
import type { WalletConnectRelay } from './relay/relay'
import { ChangedRequest, type Respond } from './relay/relay-wire.ts'

export const rejected = { code: 4001, message: 'User rejected the request' }
export const expired = { code: -32000, message: 'The dApp request expired.' }

export interface ResponseContext {
  readonly address: string
  error: string
  is_current_relay(client: WalletConnectRelay): boolean
}

type RequestId = Pick<RequestEvent, 'topic' | 'id'>
export interface ReviewedRequest {
  event: RequestId
  expires_at: number
  handle: string
  fingerprint: string
}

interface PublicationEffect {
  run: () => Promise<unknown>
  failure: string
}

const pending_response =
  'The relay response is pending. The wallet will retry until this request expires.'

// Rust permits 16 grants with 128 live request IDs each. Protocol errors share this cache.
const cache_limit = 16 * 128

interface ResponseEntry {
  key: string
  client: WalletConnectRelay
  address: string
  args: Parameters<Respond>[0]
  fingerprint?: string
  handle?: string
  expires_at: number
  after_publication?: PublicationEffect
  expiry_timer?: ReturnType<typeof setTimeout>
  retry_timer?: ReturnType<typeof setTimeout>
  release?: () => void
  flight?: Promise<void>
  retry_ms: number
  paused: boolean
  published: boolean
}

/** WalletKit retains the head of its queue when publication fails. Cache only
 * terminal replies: a retry cannot trigger another approval or broadcast. */
export class WalletConnectResponses {
  private readonly entries = new Map<string, ResponseEntry>()

  constructor(private readonly wallet: ResponseContext) {}

  clear(topic?: string) {
    for (const entry of this.entries.values()) {
      if (topic === undefined || topic === entry.args.topic) this.remove(entry)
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
    if (entry.expires_at * 1000 <= Date.now()) {
      this.remove(entry)
      return false
    }
    if (entry.fingerprint && entry.fingerprint !== fingerprint) {
      this.pause(entry)
      throw new ChangedRequest()
    }
    const conflict = this.entries.get(`${key}/conflict`)
    if (conflict) this.remove(conflict)
    entry.paused = false
    await this.attempt(entry)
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
    const previous = this.entries.get(key)
    if (previous) this.remove(previous)
    if (this.entries.size >= cache_limit) this.evict_oldest()

    const entry: ResponseEntry = {
      key,
      client,
      address: this.wallet.address,
      args: { topic, response: { id, jsonrpc: '2.0', ...body } },
      fingerprint,
      handle,
      expires_at,
      after_publication,
      retry_ms: 1000,
      paused: false,
      published: false,
    }
    this.entries.set(key, entry)
    entry.expiry_timer = setTimeout(
      () => this.remove(entry),
      expires_at * 1000 - Date.now(),
    )
    return this.attempt(entry)
  }

  private cache_key(topic: string, id: number, fingerprint?: string) {
    const key = `${topic}/${id}`
    const original = this.entries.get(key)
    if (!original?.fingerprint || original.fingerprint === fingerprint)
      return key

    // A conflicting request can need its own retry, but must never replace the reviewed result.
    this.pause(original)
    return `${key}/conflict`
  }

  private evict_oldest() {
    const entries = [...this.entries.values()]
    this.remove(entries.find(entry => entry.published) ?? entries[0])
  }

  private pause(entry: ResponseEntry) {
    entry.paused = true
    clearTimeout(entry.retry_timer)
  }

  private remove(entry: ResponseEntry) {
    clearTimeout(entry.retry_timer)
    clearTimeout(entry.expiry_timer)
    if (this.entries.get(entry.key) === entry) this.entries.delete(entry.key)
    entry.release?.()
  }

  private current(entry: ResponseEntry) {
    return (
      this.entries.get(entry.key) === entry &&
      this.wallet.is_current_relay(entry.client) &&
      entry.address === this.wallet.address &&
      !!entry.client.session(entry.args.topic) &&
      entry.expires_at * 1000 > Date.now()
    )
  }

  private async attempt(entry: ResponseEntry) {
    if (entry.flight) return entry.flight
    if (!this.current(entry)) return this.remove(entry)
    if (entry.paused) return
    clearTimeout(entry.retry_timer)
    entry.published = false

    // Disconnect or expiry must release the review even if the host never replies.
    const cancelled = new Promise<void>(resolve => {
      entry.release = resolve
    })
    entry.flight = Promise.race([this.publish(entry), cancelled])
      .catch(error => this.publication_failed(entry, error))
      .finally(() => {
        entry.flight = undefined
        entry.release = undefined
        this.schedule_retry(entry)
      })
    return entry.flight
  }

  private async publish(entry: ResponseEntry) {
    const { client, args, fingerprint, handle } = entry
    await client.respondSessionRequest(args, fingerprint, handle)
    if (!this.current(entry) || entry.paused) return
    entry.published = true
    if (this.wallet.error === pending_response) this.wallet.error = ''

    // Redelivery must not repeat a receipt or chainChanged, even if the effect fails.
    const effect = entry.after_publication
    if (!effect) return
    entry.after_publication = undefined
    try {
      await effect.run()
    } catch {
      if (this.current(entry) && !entry.paused)
        this.wallet.error = effect.failure
    }
  }

  private publication_failed(entry: ResponseEntry, error: unknown) {
    if (!this.current(entry) || entry.paused) return
    if (error instanceof ChangedRequest) {
      this.pause(entry)
      this.wallet.error = error.message
    } else {
      // A transport failure must not hide a broadcast warning or rejection.
      this.wallet.error ||= pending_response
    }
  }

  private schedule_retry(entry: ResponseEntry) {
    if (!this.current(entry)) return this.remove(entry)
    if (entry.paused || entry.published) return
    const remaining = entry.expires_at * 1000 - Date.now()
    if (remaining <= entry.retry_ms) return
    entry.retry_timer = setTimeout(
      () => void this.attempt(entry),
      entry.retry_ms,
    )
    entry.retry_ms = Math.min(30_000, entry.retry_ms * 2)
  }
}
