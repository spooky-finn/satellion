import { commands, type WalletConnectSettings } from '../../../bindings/eth'
import { unwrap_result } from '../../../lib/handle_err'
import {
  build_proposal,
  type ConnectedApp,
  pairing_topic,
  type Proposal,
  type ProposalEvent,
  type RequestEvent,
} from '../walletconnect/protocol'
import { open_relay, type WalletConnectRelay } from '../walletconnect/relay'
import { WalletConnectRequests } from '../walletconnect/request-review.svelte'

interface Pairing {
  topic: string
  timer: ReturnType<typeof setTimeout>
}

const pairing_timeout_ms = 45_000
const max_sessions = 16

const connection_rejected = {
  code: 5000,
  message: 'User rejected the connection',
}

/** Owns the relay and the dApp sessions for the current wallet account. */
export class WalletConnectVM {
  open = $state(false)
  uri = $state('')
  error = $state('')
  address = $state('')
  settings = $state.raw<WalletConnectSettings>()
  sessions = $state.raw<ConnectedApp[]>([])

  proposal = $state.raw<Proposal>()

  private connecting = $state(false)
  private pairing = $state.raw<Pairing>()
  private authorizing = $state.raw<Promise<void>>()

  private readonly requests = new WalletConnectRequests(this)
  private client?: WalletConnectRelay
  private context = new AbortController()
  private retiring?: WalletConnectRelay
  private offline_transitions = 0

  constructor(private readonly make_relay = open_relay) {}

  get busy() {
    return this.connecting || this.authorizing !== undefined
  }

  get waiting() {
    return this.pairing !== undefined
  }

  get request() {
    return this.requests.review
  }

  get busy_approving() {
    return this.requests.busy
  }

  private get reviewing() {
    return !!this.proposal || this.requests.has_pending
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

  async show(address: string) {
    this.open = true
    this.address = address
    this.error = ''
    const { signal } = this.context

    try {
      const settings = await commands
        .walletconnectSettings()
        .then(unwrap_result)
      if (!signal.aborted) this.settings = settings
    } catch {
      if (!signal.aborted) this.error = 'Could not load WalletConnect settings.'
    }
  }

  async connect() {
    const settings = this.settings
    if (
      this.offline_transitions > 0 ||
      !this.open ||
      !settings ||
      settings.disabled_reason ||
      this.busy ||
      this.waiting ||
      this.reviewing
    )
      return

    const { signal } = this.context
    const uri = this.uri.trim()
    this.uri = ''
    this.error = ''
    this.connecting = true

    try {
      const topic = await pairing_topic(uri)
      if (signal.aborted) return
      this.pairing = {
        topic,
        timer: setTimeout(() => {
          if (!signal.aborted) this.recover_pairing()
        }, pairing_timeout_ms),
      }
      const client =
        this.client ?? (await this.start_relay(settings.project_id, signal))
      if (!client || signal.aborted || this.reviewing) return
      await client.pair({ uri })
    } catch {
      if (!signal.aborted) {
        this.clear_pairing()
        this.error =
          'Could not pair. Check the Project ID and connection, then try a fresh WalletConnect link.'
      }
    } finally {
      if (!signal.aborted) this.connecting = false
    }
  }

  private async on_proposal(client: WalletConnectRelay, event: ProposalEvent) {
    if (this.proposal?.id === event.id) return
    const { settings, address, pairing } = this
    this.sessions = this.sessions.filter(
      session => session.expires_at * 1000 > Date.now(),
    )

    try {
      if (
        !settings ||
        !address ||
        !pairing ||
        event.params.pairingTopic !== pairing.topic ||
        this.reviewing ||
        this.sessions.length >= max_sessions
      ) {
        throw new Error('No matching WalletConnect pairing.')
      }
      const proposal = await build_proposal(event, settings, address)
      if (client !== this.client || this.proposal?.id === event.id) return
      if (this.pairing !== pairing || this.reviewing)
        throw new Error('No matching WalletConnect pairing.')

      this.clear_pairing()
      this.proposal = proposal
    } catch (error) {
      if (client !== this.client) return
      if (
        this.pairing === pairing &&
        event.params.pairingTopic === pairing?.topic
      )
        this.clear_pairing()
      this.error =
        error instanceof Error
          ? error.message
          : 'Could not approve the proposed networks and methods.'
      await client
        .rejectSession({
          id: event.id,
          reason: {
            code: 5100,
            message: 'Wallet cannot approve the proposed session',
          },
        })
        .catch(() => {})
    }
  }

  async decide_proposal(approved: boolean) {
    const { proposal, client } = this
    if (!proposal || !client || this.authorizing) return

    this.error = ''
    const operation = approved
      ? this.approve_session(client, proposal)
      : client.rejectSession({ id: proposal.id, reason: connection_rejected })
    this.authorizing = operation

    try {
      await operation
    } catch {
      if (client === this.client)
        this.error = 'Could not confirm the WalletConnect session.'
    } finally {
      if (client === this.client) {
        if (this.proposal === proposal) this.proposal = undefined
        this.authorizing = undefined
      }
    }
  }

  private async approve_session(
    client: WalletConnectRelay,
    proposal: Proposal,
  ) {
    const { topic, expiry } = await client.approveSession({
      id: proposal.id,
      namespaces: proposal.namespaces,
    })
    try {
      if (client !== this.client || !client.session(topic))
        throw new Error('Wallet context changed.')
      await commands
        .walletconnectAuthorize({
          topic,
          address: proposal.address,
          origin: proposal.peer.origin,
          sdk_verified_origin: proposal.peer.verified
            ? proposal.peer.origin
            : null,
          expires_at: expiry,
          chains: proposal.chains,
        })
        .then(unwrap_result)
      if (client !== this.client || !client.session(topic))
        throw new Error('Wallet context changed.')
      this.sessions = [
        ...this.sessions,
        {
          ...proposal.peer,
          topic,
          chains: proposal.chains,
          expires_at: expiry,
        },
      ]
    } catch (error) {
      await this.remove_session(client, topic)
      await client.disconnect(topic).catch(() => {})
      throw error
    }
  }

  private async on_request(
    client: WalletConnectRelay,
    event: RequestEvent,
    expiry: number,
  ) {
    // A dApp can send its first request while Rust is still installing its grant.
    await this.authorizing?.catch(() => {})
    if (client !== this.client) return
    await this.requests.receive(client, event, expiry)
  }

  async decide_request(approved: boolean) {
    if (this.client) await this.requests.decide(this.client, approved)
  }

  private async remove_session(client: WalletConnectRelay, topic: string) {
    if (client === this.client) {
      this.requests.disconnect(topic)
      this.sessions = this.sessions.filter(session => session.topic !== topic)
    }
    await commands.walletconnectDisconnect(topic).catch(() => {})
  }

  async disconnect(topic: string) {
    const client = this.client
    if (!client) return
    await this.remove_session(client, topic)
    try {
      await client.disconnect(topic)
    } catch {
      if (client === this.client)
        this.error =
          'Disconnected locally. The relay could not notify the dApp.'
    }
  }

  close() {
    if (this.request) {
      void this.decide_request(false)
    } else if (this.proposal) {
      void this.decide_proposal(false)
    } else {
      this.clear_pairing()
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
    this.authorizing = undefined
    this.clear_pairing()
    this.proposal = undefined
    this.open = false
    this.uri = ''
    this.error = ''
    this.connecting = false
    this.address = ''
    this.settings = undefined
    this.sessions = []

    const owned = client ?? this.retiring
    return owned ? this.retire(owned, notify_dapps) : Promise.resolve()
  }

  private async start_relay(project_id: string, signal: AbortSignal) {
    await this.retiring?.close(true)
    if (signal.aborted || this.offline_transitions > 0) return
    const client = this.make_relay(project_id, {
      proposal: (relay, event) => {
        if (relay === this.client) void this.on_proposal(relay, event)
      },
      request: (relay, event, expiry) => {
        if (relay === this.client) void this.on_request(relay, event, expiry)
      },
      invalid_request: (relay, topic, id, expiry) => {
        if (relay === this.client)
          void this.requests.reject_invalid(relay, topic, id, expiry)
      },
      session_ended: (relay, topic) => {
        if (relay === this.client) void this.remove_session(relay, topic)
      },
      proposal_expired: (relay, id) => {
        if (relay === this.client && this.proposal?.id === id) {
          this.proposal = undefined
          this.error = 'The connection proposal expired.'
        }
      },
    })
    // Record ownership before SDK initialization or network activity completes.
    // A reset can now destroy even a host whose ready promise never settles.
    this.client = client
    try {
      await client.ready
    } catch (error) {
      if (client === this.client) {
        this.client = undefined
        await this.retire(client, false)
      }
      throw error
    }
    if (signal.aborted || client !== this.client) return
    return client
  }

  private recover_pairing() {
    const { settings, address, open } = this
    const names = this.sessions.map(session => session.name)
    void this.reset(false)
    this.open = open
    this.settings = settings
    this.address = address
    this.error = [
      'Pairing timed out. Copy a fresh link from the dApp and try again.',
      ...(names.length ? [`Disconnected dApps: ${names.join(', ')}.`] : []),
    ].join(' ')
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

  private clear_pairing() {
    clearTimeout(this.pairing?.timer)
    this.pairing = undefined
  }
}
