import type { RequestEvent, RpcError } from './protocol'
import type { WalletConnectRelay } from './relay'
import { ChangedRequest } from './relay-wire.ts'

export interface ResponseContext {
  readonly address: string
  error: string
  is_current_relay(client: WalletConnectRelay): boolean
}

type RequestId = Pick<RequestEvent, 'topic' | 'id'>
interface ReviewedRequest {
  event: RequestId
  expires_at: number
  handle: string
  fingerprint: string
}

const pending_response =
  'The relay response is pending. The wallet will retry until this request expires.'

// WalletKit retains the head of its request queue when publication throws.
// Retry only the terminal response, within the original session and deadline.
interface ResponseEntry {
  topic: string
  fingerprint?: string
  expires_at: number
  active: () => boolean
  publish: (active: () => boolean) => Promise<void>
  expiry_timer?: ReturnType<typeof setTimeout>
  retry_timer?: ReturnType<typeof setTimeout>
  release?: () => void
  flight?: Promise<void>
  retry_ms: number
  paused: boolean
  published: boolean
}

export class WalletConnectResponses {
  private entries = new Map<string, ResponseEntry>()

  constructor(private readonly wallet: ResponseContext) {}

  clear(topic?: string) {
    for (const [key, entry] of this.entries) {
      if (topic === undefined || topic === entry.topic) this.remove(key, entry)
    }
  }

  send_result(
    client: WalletConnectRelay,
    request: ReviewedRequest,
    result: string,
  ) {
    return this.deliver(
      client,
      request.event,
      { result },
      request.expires_at,
      request,
    )
  }

  async send_error(
    client: WalletConnectRelay,
    event: RequestId,
    error: RpcError,
    expires_at?: number,
  ) {
    if (!this.wallet.is_current_relay(client)) return
    const deadline = Math.min(
      expires_at ?? 0,
      client.session(event.topic)?.expiry ?? 0,
    )
    if (
      deadline * 1000 > Date.now() &&
      deadline * 1000 <= Date.now() + 7 * 86_400_000
    ) {
      await this.deliver(client, event, { error }, deadline)
      return
    }
    // An expired or unknown request has no remaining redelivery window.
    await client
      .respondSessionRequest({
        topic: event.topic,
        response: { id: event.id, jsonrpc: '2.0', error },
      })
      .catch(() => {})
  }

  async retry(topic: string, id: number, fingerprint: string) {
    const key = `${topic}/${id}`
    const entry = this.entries.get(key)
    if (!entry) return false
    if (entry.expires_at * 1000 <= Date.now()) {
      this.remove(key, entry)
      return false
    }
    if (entry.fingerprint && entry.fingerprint !== fingerprint) {
      this.pause(entry)
      throw new ChangedRequest()
    }
    const conflict_key = `${key}/conflict`
    const conflict = this.entries.get(conflict_key)
    if (conflict) this.remove(conflict_key, conflict)
    entry.paused = false
    await this.attempt(key, entry)
    return true
  }

  private async deliver(
    client: WalletConnectRelay,
    { topic, id }: RequestId,
    body: { result: string } | { error: RpcError },
    expires_at: number,
    reviewed?: ReviewedRequest,
  ) {
    const { fingerprint, handle } = reviewed ?? {}
    const address = this.wallet.address
    const response = { id, jsonrpc: '2.0' as const, ...body }
    await this.enqueue(id, {
      topic,
      expires_at,
      fingerprint,
      active: () =>
        this.wallet.is_current_relay(client) &&
        address === this.wallet.address &&
        !!client.session(topic),
      publish: async active => {
        if (!active()) return
        await client.respondSessionRequest(
          { topic, response },
          fingerprint,
          handle,
        )
        if (!active()) return
        if (this.wallet.error === pending_response) this.wallet.error = ''
      },
    })
  }

  private async enqueue(
    id: number,
    options: Pick<
      ResponseEntry,
      'topic' | 'fingerprint' | 'expires_at' | 'active' | 'publish'
    >,
  ) {
    let key = `${options.topic}/${id}`
    const original = this.entries.get(key)
    if (original?.fingerprint && options.fingerprint !== original.fingerprint) {
      // A protocol error for a conflicting request must not overwrite the
      // reviewed result. Its own delivery may also need to wait for the relay.
      this.pause(original)
      key += '/conflict'
    }
    const previous = this.entries.get(key)
    if (previous) this.remove(key, previous)
    // Rust permits 16 grants with 128 live request IDs each. Unreviewed
    // protocol errors share the cache, so bound their memory use as well.
    if (this.entries.size >= 2048) {
      const entries = [...this.entries]
      const [key, entry] =
        entries.find(([, entry]) => entry.published) ?? entries[0]
      this.remove(key, entry)
    }
    const entry: ResponseEntry = {
      ...options,
      retry_ms: 1000,
      paused: false,
      published: false,
    }
    this.entries.set(key, entry)
    entry.expiry_timer = setTimeout(
      () => this.remove(key, entry),
      entry.expires_at * 1000 - Date.now(),
    )
    await this.attempt(key, entry)
  }

  private pause(entry: ResponseEntry) {
    entry.paused = true
    clearTimeout(entry.retry_timer)
  }

  private remove(key: string, entry: ResponseEntry) {
    clearTimeout(entry.retry_timer)
    clearTimeout(entry.expiry_timer)
    if (this.entries.get(key) === entry) this.entries.delete(key)
    entry.release?.()
  }

  private async attempt(key: string, entry: ResponseEntry) {
    if (entry.flight) return entry.flight
    const current = () =>
      this.entries.get(key) === entry &&
      entry.active() &&
      entry.expires_at * 1000 > Date.now()
    const active = () => current() && !entry.paused
    if (!current()) {
      this.remove(key, entry)
      return
    }
    if (entry.paused) return
    clearTimeout(entry.retry_timer)
    entry.published = false
    const cancelled = new Promise<void>(resolve => {
      entry.release = resolve
    })
    entry.flight = Promise.race([entry.publish(active), cancelled])
      .then(() => {
        entry.published = true
      })
      .catch(error => {
        if (!active()) return
        if (error instanceof ChangedRequest) {
          this.pause(entry)
          this.wallet.error = error.message
        } else {
          this.wallet.error = pending_response
        }
      })
      .finally(() => {
        entry.flight = undefined
        entry.release = undefined
        if (!current()) {
          this.remove(key, entry)
          return
        }
        const remaining = entry.expires_at * 1000 - Date.now()
        if (!entry.paused && !entry.published && remaining > entry.retry_ms) {
          entry.retry_timer = setTimeout(
            () => void this.attempt(key, entry),
            entry.retry_ms,
          )
          entry.retry_ms = Math.min(30_000, entry.retry_ms * 2)
        }
      })
    return entry.flight
  }
}
