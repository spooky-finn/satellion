import { commands, type WalletConnectSettings } from '../bindings/walletconnect'
import { unwrap_result } from '../lib/handle_err'
import type { WalletConnectIntegration } from './integration'
import { ConnectedApp, type RequestEvent } from './protocol'
import {
  open_relay,
  type RelayHandlers,
  type WalletConnectRelay,
} from './relay/relay'
import { WalletConnectRequests } from './request-review.svelte'
import { connection_timeout_ms, WalletConnectSessions } from './sessions.svelte'

/** Owns the relay and the dApp sessions for the current wallet account.
 * The abort signal protects work begun before a relay exists. Once created,
 * only callbacks from the current relay may update the wallet.
 */
export class WalletConnectVM {
  open = $state(false)
  uri = $state('')
  error = $state('')
  address = $state('')
  settings = $state.raw<WalletConnectSettings>()

  private connecting = $state(false)
  private readonly requests: WalletConnectRequests
  private readonly connections: WalletConnectSessions
  private client?: WalletConnectRelay
  private context = new AbortController()
  private retiring?: WalletConnectRelay
  private activating = $state.raw<Promise<void>>()
  private offline_transitions = 0

  constructor(
    private readonly integration: WalletConnectIntegration,
    private readonly make_relay = open_relay,
  ) {
    this.requests = new WalletConnectRequests(this, integration)
    this.connections = new WalletConnectSessions(this, this.requests)
  }

  get policy() {
    return this.integration.policy
  }

  get network() {
    return this.policy.network
  }

  get busy() {
    return this.connecting || this.connections.busy
  }

  get restoring() {
    return this.activating !== undefined
  }

  get waiting() {
    return this.connections.waiting
  }

  get sessions() {
    return this.connections.connected
  }

  get proposal() {
    return this.connections.proposal
  }

  get request() {
    return this.requests.review
  }

  get busy_approving() {
    return this.requests.busy
  }

  get result() {
    return this.integration.outcomes.result
  }

  get uncertain_broadcasts() {
    return this.integration.outcomes.uncertain_broadcasts(
      this.address.toLowerCase(),
    )
  }

  is_current_relay(client: WalletConnectRelay) {
    return client === this.client
  }

  chain_name(chain: number) {
    return (
      this.settings?.chains.find(network => network.id === chain)?.name ??
      String(chain)
    )
  }

  show(address: string) {
    if (this.offline_transitions > 0) return Promise.resolve()
    const activation = this.activate(address)
    this.open = true
    return activation
  }

  /** Restore in the background on unlock; only share work within one account. */
  activate(address: string): Promise<void> {
    if (!address || this.offline_transitions > 0) return Promise.resolve()
    if (this.address && this.address !== address) void this.reset(false)
    if (this.activating) return this.activating
    this.address = address
    this.error = ''
    const { signal } = this.context
    this.activating = this.restore_sessions(signal).finally(() => {
      if (!signal.aborted) this.activating = undefined
    })
    return this.activating
  }

  private async restore_sessions(signal: AbortSignal) {
    try {
      const settings = await commands
        .walletconnectSettings()
        .then(unwrap_result)
      if (signal.aborted) return
      const saved = (settings.saved ?? []).filter(grant =>
        ConnectedApp.saved_for(grant, this.address, this.policy),
      )
      this.settings = { ...settings, saved }
      if (!this.client && !settings.disabled_reason && saved.length) {
        await this.start_relay(settings.project_id, signal)
      }
    } catch {
      if (signal.aborted) return
      if (!this.client) this.settings = undefined
      this.error = 'Could not load WalletConnect connections.'
    }
  }

  async connect() {
    const settings = this.settings
    if (
      this.offline_transitions > 0 ||
      this.restoring ||
      !this.open ||
      !settings ||
      settings.disabled_reason ||
      this.busy ||
      this.waiting ||
      this.connections.reviewing
    )
      return

    const { signal } = this.context
    const uri = this.uri.trim()
    this.uri = ''
    this.error = ''
    this.integration.outcomes.clear_result()
    this.connecting = true

    try {
      this.connections.begin_pairing(uri, () => {
        if (!signal.aborted) this.recover_pairing()
      })
      const client =
        this.client ?? (await this.start_relay(settings.project_id, signal))
      if (
        !client ||
        signal.aborted ||
        !this.waiting ||
        this.connections.reviewing
      )
        return
      await client.pair({ uri })
    } catch {
      if (!signal.aborted) {
        this.connections.cancel_pairing()
        this.error =
          'Could not pair. Check the Project ID and connection, then try a fresh WalletConnect link.'
      }
    } finally {
      if (!signal.aborted) this.connecting = false
    }
  }

  async decide_proposal(approved: boolean) {
    if (this.client) await this.connections.decide(this.client, approved)
  }

  private async on_request(
    client: WalletConnectRelay,
    event: RequestEvent | Pick<RequestEvent, 'topic' | 'id'>,
    expiry: number,
  ) {
    // WalletKit may deliver queued requests before restored or new grants are visible.
    await this.activating
    await this.connections.wait_for_authorization()
    if (client !== this.client) return
    if ('params' in event) await this.requests.receive(client, event, expiry)
    else
      await this.requests.reject_invalid(client, event.topic, event.id, expiry)
  }

  async decide_request(approved: boolean) {
    if (this.client) await this.requests.decide(this.client, approved)
  }

  async disconnect(topic: string) {
    const client = this.client
    if (!client) return
    try {
      await this.connections.remove(client, topic)
      await client.disconnect(topic)
    } catch {
      if (client === this.client)
        this.error = 'Could not finish disconnecting the dApp.'
    }
  }

  close() {
    if (this.request) {
      void this.decide_request(false)
    } else if (this.proposal) {
      void this.decide_proposal(false)
    } else {
      this.connections.cancel_pairing()
      this.open = false
      this.uri = ''
    }
  }

  reset(notify_dapps = true) {
    const client = this.client
    this.requests.reset()
    this.context.abort()
    this.context = new AbortController()
    this.client = undefined
    this.activating = undefined
    this.connections.reset()
    this.open = false
    this.uri = ''
    this.error = ''
    this.connecting = false
    this.address = ''
    this.settings = undefined

    const owned = client ?? this.retiring
    return owned ? this.retire(owned, notify_dapps) : Promise.resolve()
  }

  private relay_handlers(): RelayHandlers {
    return {
      proposal: (relay, event) => {
        void this.connections.receive(relay, event)
      },
      request: (relay, event, expiry) => {
        if (relay === this.client) void this.on_request(relay, event, expiry)
      },
      invalid_request: (relay, topic, id, expiry) => {
        if (relay === this.client)
          void this.on_request(relay, { topic, id }, expiry)
      },
      session_ended: (relay, topic) => {
        void this.connections.remove(relay, topic).catch(() => {
          if (relay === this.client)
            this.error = 'Could not remove the saved connection.'
        })
      },
      proposal_expired: (relay, id) => {
        if (relay === this.client) this.connections.expire(id)
      },
    }
  }

  private async start_relay(project_id: string, signal: AbortSignal) {
    // Never let two hosts own the same SDK session keys at once.
    await this.retiring?.close(false)
    if (signal.aborted || this.offline_transitions > 0) return
    const client = this.make_relay(project_id, this.relay_handlers())
    // Record ownership before SDK initialization or network activity completes.
    // A reset can now destroy even a host whose ready promise never settles.
    this.client = client
    try {
      // Interactive pairing already has a timer that covers SDK startup.
      if (this.waiting) await client.ready
      else await this.wait_for_restore(client)
    } catch (error) {
      if (client === this.client) {
        this.client = undefined
        await this.retire(client, false)
      }
      throw error
    }
    if (signal.aborted || client !== this.client) return
    this.connections.restore(client)
    return client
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

  private recover_pairing() {
    const { address, open } = this
    void this.reset(false)
    this.open = open
    void this.activate(address)
    this.error =
      'Pairing timed out. Copy a fresh link from the dApp and try again.'
  }

  async while_relay_offline<T>(operation: () => Promise<T>) {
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
    const done = client.close(notify)
    void done.then(
      () => {
        if (this.retiring === client) this.retiring = undefined
      },
      () => {
        this.error = 'Could not close the WalletConnect host. Try again.'
      },
    )
    return done
  }
}
