import {
  commands,
  type WalletConnectOutcome,
  type WalletConnectReview,
  type WalletConnectSettings,
} from '../../../bindings/eth'
import { unwrap_result } from '../../../lib/handle_err'
import {
  build_proposal,
  type ConnectedApp,
  chain_number,
  type Proposal,
  type ProposalEvent,
  pairing_topic,
  type Request,
  type RequestEvent,
  type RpcError,
  request_payload,
  verified_peer,
} from '../walletconnect/protocol'
import { WalletConnectResponses } from '../walletconnect/responses'
import { open_relay, type WalletConnectRelay } from '../walletconnect/relay'

type PendingRequest = Request & {
  kind: 'request'
  handle: string
  fingerprint: string
  expires_at: number
  timer: ReturnType<typeof setTimeout>
} & (
    | { phase: 'preparing'; review?: never }
    | { phase: 'settling'; expired: boolean; review?: never }
    | { phase: 'ready' | 'approving'; review: WalletConnectReview }
  )

type Pending = ({ kind: 'proposal' } & Proposal) | PendingRequest

interface Pairing {
  topic: string
  timer: ReturnType<typeof setTimeout>
}

interface UncertainBroadcast {
  address: string
  chain: number
  hash: string
}

const pending_response =
  'The relay response is pending. The wallet will retry until this request expires.'
const rejected = { code: 4001, message: 'User rejected the request' }
const expired = { code: -32000, message: 'The dApp request expired.' }
const connection_rejected = {
  code: 5000,
  message: 'User rejected the connection',
}

function same_request(event: RequestEvent, current?: RequestEvent) {
  return current?.id === event.id && current.topic === event.topic
}

export class WalletConnectVM {
  open = $state(false)
  uri = $state('')
  error = $state('')
  result = $state.raw<{ hash: string }>()
  address = $state('')
  settings = $state.raw<WalletConnectSettings>()
  sessions = $state.raw<ConnectedApp[]>([])

  private connecting = $state(false)
  private pairing = $state.raw<Pairing>()
  private pending = $state.raw<Pending>()
  private authorizing = $state.raw<Promise<void>>()
  private uncertain = $state.raw<UncertainBroadcast[]>([])

  private responses = new WalletConnectResponses()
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

  get proposal() {
    return this.pending?.kind === 'proposal' ? this.pending : undefined
  }

  get request() {
    const request = this.active_request
    return request?.phase !== 'settling' ? request : undefined
  }

  get busy_approving() {
    const phase = this.active_request?.phase
    return phase === 'approving' || phase === 'settling'
  }

  get uncertain_broadcasts() {
    return this.uncertain.filter(entry => entry.address === this.address)
  }

  private get active_request() {
    return this.pending?.kind === 'request' ? this.pending : undefined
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
      this.pending
    )
      return

    const { signal } = this.context
    const uri = this.uri.trim()
    this.uri = ''
    this.error = ''
    this.result = undefined
    this.connecting = true

    try {
      const topic = await pairing_topic(uri)
      if (signal.aborted) return
      this.pairing = {
        topic,
        timer: setTimeout(() => {
          if (!signal.aborted) this.recover_pairing()
        }, 45_000),
      }
      const client =
        this.client ?? (await this.start(settings.project_id, signal))
      if (!client || signal.aborted || this.pending) return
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

  private async start(project_id: string, signal: AbortSignal) {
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
          void this.respond_error(
            relay,
            { topic, id },
            {
              code: -32602,
              message: 'Invalid or oversized request parameters',
            },
            expiry,
          )
      },
      session_ended: (relay, topic) => {
        if (relay === this.client) void this.remove_session(relay, topic)
      },
      proposal_expired: (relay, id) => {
        if (relay === this.client && this.proposal?.id === id) {
          this.pending = undefined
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
        this.pending ||
        this.sessions.length >= 16
      ) {
        throw new Error('No matching WalletConnect pairing.')
      }
      const proposal = await build_proposal(event, settings, address)
      if (client !== this.client || this.proposal?.id === event.id) return
      if (this.pairing !== pairing || this.pending)
        throw new Error('No matching WalletConnect pairing.')

      this.clear_pairing()
      this.pending = { kind: 'proposal', ...proposal }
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
        if (this.proposal === proposal) this.pending = undefined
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
    await this.authorizing?.catch(() => {})
    if (client !== this.client) return
    if (same_request(event, this.active_request?.event)) return

    const app = this.sessions.find(session => session.topic === event.topic)
    const sdk_session = client.session(event.topic)
    const chain = chain_number(event.params.chainId)
    const method = event.params.request.method
    if (
      !app ||
      !sdk_session ||
      !app.chains.some(
        grant => grant.id === chain && grant.methods.includes(method),
      )
    ) {
      await this.respond_error(
        client,
        event,
        {
          code: 4100,
          message: 'Request is outside the approved session',
        },
        expiry,
      )
      return
    }

    let preparing: PendingRequest | undefined
    try {
      const request_peer = verified_peer(
        event.verifyContext,
        sdk_session.peer.metadata,
      )
      if (
        app.verified &&
        request_peer.verified &&
        app.origin !== request_peer.origin
      )
        throw new Error('The verified dApp domain changed.')

      const peer = {
        name: app.name,
        origin: app.origin,
        verified: app.verified && request_peer.verified,
      }
      const request = { event, peer, chain }
      const handle = crypto.randomUUID().replaceAll('-', '')
      const payload = request_payload(
        request,
        sdk_session.expiry,
        expiry,
        handle,
      )
      const digest = await crypto.subtle.digest(
        'SHA-256',
        new TextEncoder().encode(
          JSON.stringify([
            payload.chain,
            payload.method,
            payload.verified_origin,
            payload.params_json,
          ]),
        ),
      )
      const fingerprint = Array.from(new Uint8Array(digest)).join(',')
      if (client !== this.client || !this.sessions.includes(app)) return
      if (await this.responses.retry(event.topic, event.id, fingerprint)) return
      if (
        client !== this.client ||
        same_request(event, this.active_request?.event)
      )
        return
      if (this.pending) {
        await this.respond_error(
          client,
          event,
          {
            code: -32002,
            message: 'Another request is awaiting review',
          },
          expiry,
        )
        return
      }

      preparing = {
        kind: 'request',
        ...request,
        phase: 'preparing',
        fingerprint,
        handle,
        expires_at: payload.expires_at,
        timer: setTimeout(
          () => void this.expire_request(client, handle),
          payload.expires_at * 1000 - Date.now(),
        ),
      }
      this.error = ''
      this.result = undefined
      this.pending = preparing
      this.open = true
      const review = await commands
        .walletconnectPrepare(payload)
        .then(unwrap_result)

      if (client === this.client && this.active_request === preparing)
        this.pending = { ...preparing, phase: 'ready', review }
      else await this.reject_native(handle)
    } catch (error) {
      if (client !== this.client || (preparing && this.pending !== preparing))
        return
      if (preparing) this.settle_request(preparing)
      this.error =
        error instanceof Error
          ? error.message
          : 'The request could not be prepared.'
      await this.respond_error(
        client,
        event,
        {
          code: -32000,
          message: 'Wallet could not prepare the request',
        },
        expiry,
      )
      if (preparing) this.finish_request(client, preparing.handle)
    }
  }

  private clear_request() {
    const request = this.active_request
    if (!request) return
    clearTimeout(request.timer)
    this.pending = undefined
  }

  private settle_request(request: PendingRequest, expired = false) {
    clearTimeout(request.timer)
    this.pending = { ...request, phase: 'settling', expired, review: undefined }
  }

  private finish_request(client: WalletConnectRelay, handle: string) {
    if (client === this.client && this.active_request?.handle === handle)
      this.clear_request()
  }

  private async expire_request(client: WalletConnectRelay, handle: string) {
    const request = this.active_request
    if (
      client !== this.client ||
      request?.handle !== handle ||
      request.phase === 'settling'
    )
      return

    this.settle_request(request, true)
    this.error = expired.message
    await this.reject_native(handle)
    // Approval owns response delivery once it starts, including after expiry.
    if (request.phase === 'approving') return

    await this.respond_error(client, request.event, expired)
    this.finish_request(client, handle)
  }

  async decide_request(approved: boolean) {
    const { client, request } = this
    if (!client || !request || request.phase === 'approving') return
    if (approved && request.phase !== 'ready') return

    const { event, handle } = request
    const address = this.address
    if (approved && request.expires_at * 1000 <= Date.now()) {
      await this.expire_request(client, handle)
      return
    }

    this.error = ''
    try {
      if (!approved) {
        this.settle_request(request)
        await this.reject_native(handle)
        await this.respond_error(client, event, rejected, request.expires_at)
        return
      }

      if (request.phase !== 'ready') return
      this.pending = { ...request, phase: 'approving' }
      let outcome: WalletConnectOutcome
      try {
        outcome = await commands
          .walletconnectApprove(handle)
          .then(unwrap_result)
      } catch (error) {
        const current = this.active_request
        if (
          current?.phase === 'settling' &&
          current.handle === handle &&
          current.expired
        ) {
          outcome = { kind: 'expired' }
        } else {
          await this.respond_error(
            client,
            event,
            {
              code: -32000,
              message: 'Wallet could not complete the request',
            },
            request.expires_at,
          )
          throw error
        }
      }
      if (outcome.kind === 'broadcast_uncertain') {
        const { hash } = outcome
        this.uncertain = [
          { address, chain: request.chain, hash },
          ...this.uncertain.filter(
            entry => entry.hash !== hash || entry.chain !== request.chain,
          ),
        ].slice(0, 16)
      }
      if (
        client !== this.client ||
        address !== this.address ||
        !this.sessions.some(session => session.topic === event.topic)
      )
        return
      this.settle_request(request)
      this.error = ''

      switch (outcome.kind) {
        case 'rejected':
          await this.respond_error(client, event, rejected, request.expires_at)
          return
        case 'expired':
          this.error = expired.message
          await this.respond_error(client, event, expired)
          return
        case 'broadcast_uncertain':
          this.error = outcome.message
          await this.respond_error(
            client,
            event,
            {
              code: -32000,
              message:
                'Transaction may have been broadcast. Check the hash before retrying.',
              data: outcome.hash,
            },
            request.expires_at,
            handle,
            request.fingerprint,
          )
          return
        case 'submitted':
          this.result = { hash: outcome.hash }
          break
      }

      const result =
        outcome.kind === 'submitted'
          ? outcome.hash
          : outcome.kind === 'signature'
            ? outcome.signature
            : null
      await this.deliver(
        client,
        event,
        { result },
        request.expires_at,
        handle,
        request.fingerprint,
        async () => {
          const session = this.sessions.find(
            session => session.topic === event.topic,
          )
          if (
            outcome.kind === 'chain_switched' &&
            session?.chains.some(
              grant =>
                grant.id === outcome.chain &&
                grant.events.includes('chainChanged'),
            )
          ) {
            await client.emitSessionEvent({
              topic: event.topic,
              chainId: `eip155:${outcome.chain}`,
              event: {
                name: 'chainChanged',
                data: `0x${outcome.chain.toString(16)}`,
              },
            })
          }
        },
      )
    } catch (error) {
      if (client === this.client) {
        this.error = this.result
          ? 'The transaction was sent, but WalletConnect could not deliver the response. Check the transaction before retrying.'
          : error instanceof Error
            ? error.message
            : 'WalletConnect could not complete the request.'
      }
    } finally {
      this.finish_request(client, handle)
    }
  }

  private async deliver(
    client: WalletConnectRelay,
    { topic, id }: Pick<RequestEvent, 'topic' | 'id'>,
    body: { result: string | null } | { error: RpcError },
    expires_at: number,
    handle?: string,
    fingerprint?: string,
    after_publication?: () => Promise<void>,
  ) {
    const address = this.address
    const response = { id, jsonrpc: '2.0' as const, ...body }
    let acknowledged = false
    await this.responses.send(id, {
      topic,
      expires_at,
      fingerprint,
      active: () =>
        client === this.client &&
        address === this.address &&
        !!client.session(topic),
      publish: async active => {
        if (handle) {
          await commands
            .walletconnectPublication(topic, String(id), handle, false)
            .then(unwrap_result)
          if (!active()) return
        }
        await client.respondSessionRequest({ topic, response })
        if (!active()) return
        if (this.error === pending_response) this.error = ''
        if (acknowledged) return
        acknowledged = true
        // WalletKit awaits relay publication for results. Its error-response
        // path only queues publication, so it cannot acknowledge an error.
        if (handle && 'result' in body && body.result !== null) {
          await commands
            .walletconnectPublication(topic, String(id), handle, true)
            .then(unwrap_result)
            .catch(() => {
              if (active()) this.error = 'Could not record relay publication.'
            })
        }
        if (active() && after_publication)
          await after_publication().catch(() => {
            if (active())
              this.error = 'The relay could not publish the session event.'
          })
      },
      delayed: () => {
        this.error = pending_response
      },
    })
  }

  private async respond_error(
    client: WalletConnectRelay,
    event: Pick<RequestEvent, 'topic' | 'id'>,
    error: RpcError,
    expires_at?: number,
    handle?: string,
    fingerprint?: string,
  ) {
    if (client !== this.client) return
    const deadline = Math.min(
      expires_at ?? 0,
      client.session(event.topic)?.expiry ?? 0,
    )
    if (
      deadline * 1000 > Date.now() &&
      deadline * 1000 <= Date.now() + 7 * 86_400_000
    ) {
      await this.deliver(
        client,
        event,
        { error },
        deadline,
        handle,
        fingerprint,
      )
      return
    }
    if (handle) return
    // An expired or unknown request has no remaining redelivery window.
    await client
      .respondSessionRequest({
        topic: event.topic,
        response: { id: event.id, jsonrpc: '2.0', error },
      })
      .catch(() => {})
  }

  private async reject_native(handle: string) {
    await commands.walletconnectReject(handle).catch(() => {})
  }

  private async remove_session(client: WalletConnectRelay, topic: string) {
    if (client === this.client) {
      this.responses.clear(topic)
      this.sessions = this.sessions.filter(session => session.topic !== topic)
      const request = this.active_request
      if (request?.event.topic === topic) {
        if (request.phase === 'approving') this.settle_request(request)
        else if (request.phase !== 'settling') this.clear_request()
      }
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
    this.responses.clear()
    this.context.abort()
    this.context = new AbortController()
    this.client = undefined
    this.authorizing = undefined
    this.clear_pairing()
    this.clear_request()
    this.open = false
    this.uri = ''
    this.error = ''
    this.result = undefined
    this.connecting = false
    this.address = ''
    this.settings = undefined
    this.pending = undefined
    this.sessions = []

    const owned = client ?? this.retiring
    return owned ? this.retire(owned, notify_dapps) : Promise.resolve()
  }
}
