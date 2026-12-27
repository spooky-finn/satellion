import { commands, type WalletConnectSettings } from '../bindings/walletconnect'
import { unwrap_result } from '../lib/handle_err'
import {
  ConnectedApp,
  Proposal,
  type ProposalEvent,
  pairing_topic,
  type WalletConnectPolicy,
} from './protocol'
import type { WalletConnectRelay } from './relay/relay'
import { connection_timeout_ms } from './relay/relay-lifecycle'
import type { WalletConnectRequests } from './request-review.svelte'

const max_sessions = 16

interface SessionContext {
  readonly policy: WalletConnectPolicy
  readonly address: string
  readonly settings: WalletConnectSettings | undefined
  error: string
  is_current_relay(client: WalletConnectRelay): boolean
}

interface Pairing {
  topic: string
  timer: ReturnType<typeof setTimeout>
}

/** Owns the path from a pairing link to a native grant. Only publish a session
 * after both WalletKit and the wallet have accepted the reviewed permissions. */
export class WalletConnectSessions {
  private apps = $state.raw<readonly ConnectedApp[]>([])
  private pairing = $state.raw<Pairing>()
  private pending = $state.raw<Proposal>()
  private authorizing = $state.raw<Promise<void>>()

  constructor(
    private readonly wallet: SessionContext,
    private readonly requests: Pick<
      WalletConnectRequests,
      'has_pending' | 'disconnect'
    >,
  ) {}

  get connected() {
    return this.apps
  }

  get proposal() {
    return this.pending
  }

  get waiting() {
    return this.pairing !== undefined
  }

  get busy() {
    return this.authorizing !== undefined
  }

  get reviewing() {
    return !!this.pending || this.requests.has_pending
  }

  // WalletKit may deliver a queued request before native authorization finishes.
  wait_for_authorization() {
    return this.authorizing?.catch(() => {})
  }

  restore(client: WalletConnectRelay) {
    const saved = this.wallet.settings?.saved ?? []
    this.apps = saved
      .map(grant =>
        ConnectedApp.restore(
          grant,
          client.session(grant.topic),
          this.wallet.policy,
        ),
      )
      .filter(app => app !== undefined)
  }

  begin_pairing(uri: string, on_timeout: () => void) {
    this.pairing = {
      topic: pairing_topic(uri),
      timer: setTimeout(on_timeout, connection_timeout_ms),
    }
  }

  cancel_pairing() {
    clearTimeout(this.pairing?.timer)
    this.pairing = undefined
  }

  async receive(client: WalletConnectRelay, event: ProposalEvent) {
    if (!this.wallet.is_current_relay(client) || this.pending?.id === event.id)
      return
    const { settings, address } = this.wallet
    const matches =
      this.pairing && event.params.pairingTopic === this.pairing.topic
    this.apps = this.apps.filter(app => !app.expired)
    if (matches) this.cancel_pairing()

    try {
      if (
        !matches ||
        !settings ||
        !address ||
        this.reviewing ||
        this.apps.length >= max_sessions
      )
        throw new Error('No matching WalletConnect pairing.')
      this.pending = new Proposal(event, settings, address, this.wallet.policy)
    } catch (error) {
      this.wallet.error =
        error instanceof Error
          ? error.message
          : 'Could not approve the proposed permissions.'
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

  expire(id: number) {
    if (this.pending?.id !== id) return
    this.pending = undefined
    this.wallet.error = 'The connection proposal expired.'
  }

  async decide(client: WalletConnectRelay, approved: boolean) {
    const proposal = this.pending
    if (!proposal || this.busy) return
    this.wallet.error = ''
    try {
      this.authorizing = approved
        ? this.approve(client, proposal)
        : client.rejectSession({
            id: proposal.id,
            reason: { code: 5000, message: 'User rejected the connection' },
          })
      await this.authorizing
    } catch {
      if (this.wallet.is_current_relay(client))
        this.wallet.error = 'Could not confirm the WalletConnect session.'
    } finally {
      if (this.wallet.is_current_relay(client)) {
        if (this.pending === proposal) this.pending = undefined
        this.authorizing = undefined
      }
    }
  }

  private async approve(client: WalletConnectRelay, proposal: Proposal) {
    const session = await client.approveSession({
      id: proposal.id,
      namespaces: proposal.namespaces,
    })
    const { topic } = session
    try {
      this.require_live_session(client, topic)
      const grant = proposal.grant_for(session)
      await commands.walletconnectAuthorize(grant).then(unwrap_result)
      this.require_live_session(client, topic)
      this.apps = [
        ...this.apps,
        new ConnectedApp(grant, proposal.peer.name, this.wallet.policy),
      ]
    } catch (error) {
      await this.remove(client, topic).catch(() => {})
      await client.disconnect(topic).catch(() => {})
      throw error
    }
  }

  private require_live_session(client: WalletConnectRelay, topic: string) {
    if (!this.wallet.is_current_relay(client) || !client.session(topic))
      throw new Error('Wallet context changed.')
  }

  /** Revoke native access before dropping the session or notifying the dApp. */
  async remove(client: WalletConnectRelay, topic: string) {
    if (!this.wallet.is_current_relay(client)) return
    await commands.walletconnectDisconnect(topic).then(unwrap_result)
    if (!this.wallet.is_current_relay(client)) return
    this.requests.disconnect(topic)
    this.apps = this.apps.filter(app => app.topic !== topic)
  }

  reset() {
    this.cancel_pairing()
    this.pending = undefined
    this.authorizing = undefined
    this.apps = []
  }
}
