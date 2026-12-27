import type { WalletConnectRelay } from './relay/relay'
import { ChangedRequest, type Respond } from './relay/relay-wire.ts'

export interface ResponseContext {
  readonly address: string
  error: string
  is_current_relay(client: WalletConnectRelay): boolean
}

export interface PublicationEffect {
  run: () => Promise<unknown>
  failure: string
}

interface Reply {
  client: WalletConnectRelay
  args: Parameters<Respond>[0]
  fingerprint?: string
  handle?: string
  expires_at: number
}

const pending_response =
  'The relay response is pending. The wallet will retry until this request expires.'

/** One terminal reply. Only delivery is repeatable, never the wallet operation. */
export class ResponseDelivery {
  private readonly address: string
  private readonly expiry_timer: ReturnType<typeof setTimeout>
  private retry_timer?: ReturnType<typeof setTimeout>
  private retry_ms = 1000
  private flight?: Promise<void>
  private release?: () => void
  private state: 'active' | 'paused' | 'cancelled' = 'active'
  private delivered = false

  constructor(
    private readonly wallet: ResponseContext,
    private readonly reply: Reply,
    private readonly remove: () => void,
    private after_publication?: PublicationEffect,
  ) {
    this.address = wallet.address
    this.expiry_timer = setTimeout(() => this.cancel(), this.remaining_ms)
  }

  get topic() {
    return this.reply.args.topic
  }

  get published() {
    return this.delivered
  }

  get expired() {
    return this.remaining_ms <= 0
  }

  private get remaining_ms() {
    return this.reply.expires_at * 1000 - Date.now()
  }

  private get current() {
    const { client } = this.reply
    return (
      this.state !== 'cancelled' &&
      this.wallet.is_current_relay(client) &&
      this.address === this.wallet.address &&
      !!client.session(this.topic) &&
      !this.expired
    )
  }

  conflicts_with(fingerprint?: string) {
    return !!this.reply.fingerprint && this.reply.fingerprint !== fingerprint
  }

  pause() {
    if (this.state === 'cancelled') return
    this.state = 'paused'
    clearTimeout(this.retry_timer)
  }

  cancel() {
    if (this.state === 'cancelled') return
    this.state = 'cancelled'
    clearTimeout(this.retry_timer)
    clearTimeout(this.expiry_timer)
    this.remove()
    // Disconnect or expiry must release the review even if the host never replies.
    this.release?.()
  }

  async send() {
    if (!this.current) return this.cancel()
    this.state = 'active'
    if (this.flight) return this.flight
    clearTimeout(this.retry_timer)
    this.delivered = false
    const cancelled = new Promise<void>(resolve => {
      this.release = resolve
    })
    this.flight = Promise.race([this.publish(), cancelled])
      .catch(error => this.publication_failed(error))
      .finally(() => {
        this.flight = undefined
        this.release = undefined
        this.schedule_retry()
      })
    return this.flight
  }

  private async publish() {
    const { client, args, fingerprint, handle } = this.reply
    await client.respondSessionRequest(args, fingerprint, handle)
    if (!this.current || this.state !== 'active') return
    this.delivered = true
    if (this.wallet.error === pending_response) this.wallet.error = ''

    // Redelivery must not repeat a receipt or chainChanged, even if the effect fails.
    const effect = this.after_publication
    if (!effect) return
    this.after_publication = undefined
    try {
      await effect.run()
    } catch {
      if (this.current && this.state === 'active')
        this.wallet.error = effect.failure
    }
  }

  private publication_failed(error: unknown) {
    if (!this.current || this.state !== 'active') return
    if (error instanceof ChangedRequest) {
      this.pause()
      this.wallet.error = error.message
    } else {
      // A transport failure must not hide a broadcast warning or rejection.
      this.wallet.error ||= pending_response
    }
  }

  private schedule_retry() {
    if (!this.current) return this.cancel()
    if (
      this.state !== 'active' ||
      this.delivered ||
      this.remaining_ms <= this.retry_ms
    )
      return
    this.retry_timer = setTimeout(() => void this.send(), this.retry_ms)
    this.retry_ms = Math.min(30_000, this.retry_ms * 2)
  }
}
