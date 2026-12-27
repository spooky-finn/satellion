import type { open_relay, RelayHandlers, WalletConnectRelay } from './relay'

export const connection_timeout_ms = 45_000

/** Owns the SDK host across account changes. A retiring host still owns its
 * session keys until native destruction succeeds, even after a failed close. */
export class RelayLifecycle {
  private active?: WalletConnectRelay
  private retiring?: WalletConnectRelay
  private context = new AbortController()
  private offline_transitions = 0

  constructor(
    private readonly make_relay: typeof open_relay,
    private readonly handlers: RelayHandlers,
    private readonly on_close_failure: () => void,
  ) {}

  get current() {
    return this.active
  }

  get signal() {
    return this.context.signal
  }

  get offline() {
    return this.offline_transitions > 0
  }

  async start(project: string, mode: 'pair' | 'restore') {
    const { signal } = this
    if (this.retiring) await this.retire(this.retiring, false)
    if (signal.aborted || this.offline || this.active) return

    const client = this.make_relay(project, this.handlers)
    // Reset must be able to destroy a host whose initialization never finishes.
    this.active = client
    try {
      // Interactive pairing has its own deadline covering startup and the proposal.
      if (mode === 'pair') await client.ready
      else await this.wait_for_restore(client)
    } catch (error) {
      if (this.active === client) {
        this.active = undefined
        await this.retire(client, false)
      }
      throw error
    }
    if (!signal.aborted && this.active === client) return client
  }

  reset(notify: boolean) {
    this.context.abort()
    this.context = new AbortController()
    const client = this.active ?? this.retiring
    this.active = undefined
    return client ? this.retire(client, notify) : Promise.resolve()
  }

  async while_offline<T>(operation: () => Promise<T>) {
    this.offline_transitions++
    try {
      await this.reset(false)
      return await operation()
    } finally {
      this.offline_transitions--
    }
  }

  private retire(client: WalletConnectRelay, notify: boolean) {
    this.retiring = client
    // An offline close can interrupt an earlier graceful close. The channel
    // shares the native disposal, but must receive both close modes.
    const done = client.close(notify)
    void done.then(
      () => {
        if (this.retiring === client) this.retiring = undefined
      },
      () => {
        if (this.retiring === client) this.on_close_failure()
      },
    )
    return done
  }

  private async wait_for_restore(client: WalletConnectRelay) {
    let timer: ReturnType<typeof setTimeout> | undefined
    const timeout = new Promise<never>((_, reject) => {
      timer = setTimeout(
        () => reject(new Error('WalletConnect startup timed out.')),
        connection_timeout_ms,
      )
    })
    try {
      await Promise.race([client.ready, timeout])
    } finally {
      clearTimeout(timer)
    }
  }
}
