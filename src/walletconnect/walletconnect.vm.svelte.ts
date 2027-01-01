import { commands, type WalletConnectSettings } from '../bindings/walletconnect'
import { unwrap_result } from '../lib/handle_err'
import type { WalletConnectIntegration } from './integration'
import { ConnectedApp, type RequestEvent } from './protocol'
import {
  open_relay,
  type RelayHandlers,
  type WalletConnectRelay,
} from './relay/relay'
import { RelayLifecycle } from './relay/relay-lifecycle'
import { WalletConnectRequests } from './request-review.svelte'
import { WalletConnectSessions } from './sessions.svelte'

/** Coordinates the dialog, sessions and reviews for the active wallet account. */
export class WalletConnectVM {
  open = $state(false)
  uri = $state('')
  error = $state('')
  address = $state('')
  settings = $state.raw<WalletConnectSettings>()

  private connecting = $state(false)
  private readonly requests: WalletConnectRequests
  private readonly connections: WalletConnectSessions
  private readonly relay: RelayLifecycle
  private activating = $state.raw<Promise<void>>()

  constructor(
    private readonly integration: WalletConnectIntegration,
    make_relay = open_relay,
  ) {
    this.requests = new WalletConnectRequests(this, integration)
    this.connections = new WalletConnectSessions(this, this.requests)
    this.relay = new RelayLifecycle(make_relay, this.relay_handlers(), () => {
      this.error = 'Could not close the WalletConnect host. Try again.'
    })
  }

  private get client() {
    return this.relay.current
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
    if (this.relay.offline) return Promise.resolve()
    const activation = this.activate(address)
    this.open = true
    return activation
  }

  /** Restore in the background on unlock; only share work within one account. */
  activate(address: string): Promise<void> {
    if (!address || this.relay.offline) return Promise.resolve()
    if (this.address && this.address !== address) void this.reset(false)
    if (this.activating) return this.activating
    this.address = address
    this.error = ''
    const { signal } = this.relay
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
        await this.start_relay(settings.project_id, 'restore')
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
      this.relay.offline ||
      this.restoring ||
      !this.open ||
      !settings ||
      settings.disabled_reason ||
      this.busy ||
      this.waiting ||
      this.connections.reviewing
    )
      return

    const { signal } = this.relay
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
        this.client ?? (await this.start_relay(settings.project_id, 'pair'))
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

  async disconnect_all() {
    if (this.busy || this.restoring || this.busy_approving) return
    const { signal } = this.relay
    try {
      const removed = await commands
        .walletconnectDisconnectAll()
        .then(unwrap_result)
      if (removed && !signal.aborted) await this.reset(false)
    } catch {
      if (!signal.aborted)
        this.error =
          'Could not confirm removal across all accounts. Retry Disconnect all before reconnecting.'
    }
  }

  async disconnect(topic: string) {
    const client = this.client
    if (!client) return
    try {
      await this.connections.remove(client, topic)
      await client.disconnect(topic)
    } catch {
      if (client === this.client)
        this.error =
          'Could not confirm removal. Retry Disconnect before reconnecting.'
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
    this.clear_wallet()
    return this.relay.reset(notify_dapps)
  }

  while_relay_offline<T>(operation: () => Promise<T>) {
    this.clear_wallet()
    return this.relay.while_offline(operation)
  }

  private clear_wallet() {
    this.requests.reset()
    this.activating = undefined
    this.connections.reset()
    this.open = false
    this.uri = ''
    this.error = ''
    this.connecting = false
    this.address = ''
    this.settings = undefined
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

  private async start_relay(project_id: string, mode: 'pair' | 'restore') {
    const client = await this.relay.start(project_id, mode)
    if (!client || client !== this.client) return
    this.connections.restore(client)
    return client
  }

  private recover_pairing() {
    const { address, open } = this
    void this.reset(false)
    this.open = open
    void this.activate(address)
    this.error =
      'Pairing timed out. Copy a fresh link from the dApp and try again.'
  }
}
