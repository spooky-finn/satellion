import type { WalletKitTypes } from '@reown/walletkit'
import { native_transport, RelayChannel } from './relay-channel.ts'
import {
  type Args,
  decode_params,
  type RelayEvent,
  type RelaySession,
  type Transport,
  valid_proposal,
  valid_request,
  valid_session,
} from './relay-wire.ts'

export interface RelayHandlers {
  proposal(
    relay: WalletConnectRelay,
    event: WalletKitTypes.SessionProposal,
  ): void
  request(
    relay: WalletConnectRelay,
    event: WalletKitTypes.SessionRequest,
    expiry: number,
  ): void
  invalid_request(
    relay: WalletConnectRelay,
    topic: string,
    id: number,
    expiry: number,
  ): void
  session_ended(relay: WalletConnectRelay, topic: string): void
  proposal_expired(relay: WalletConnectRelay, id: number): void
}

/** Main-window view of one SDK host. Session summaries are not wallet grants. */
export class WalletConnectRelay {
  private readonly handlers: RelayHandlers
  private readonly channel: RelayChannel
  private sessions = new Map<string, RelaySession>()
  private readonly early_events: RelayEvent[] = []
  private startup: 'waiting' | 'restoring' | 'active' = 'waiting'
  private resolve_ready!: () => void
  private reject_ready!: (error: Error) => void
  readonly ready = new Promise<void>((resolve, reject) => {
    this.resolve_ready = resolve
    this.reject_ready = reject
  })

  constructor(project: string, handlers: RelayHandlers, host: Transport) {
    this.handlers = handlers
    this.channel = new RelayChannel(host)
    void this.channel
      .open(message => {
        if (message.type === 'ready') void this.start(project)
        else this.receive(message)
      })
      .catch(error => this.stop(error))
  }

  session(topic: string) {
    return this.sessions.get(topic)
  }

  pair(args: Args<'pair'>) {
    return this.channel.send({ type: 'pair', args })
  }

  approveSession(args: Args<'approveSession'>) {
    return this.channel.call({ type: 'approve', args }, reply => {
      if (
        reply.type !== 'approved' ||
        !valid_session(reply.session) ||
        this.sessions.has(reply.session.topic)
      )
        throw new Error('Invalid WalletConnect session.')
      this.sessions.set(reply.session.topic, reply.session)
      return reply.session
    })
  }

  rejectSession(args: Args<'rejectSession'>) {
    return this.channel.send({ type: 'reject', args })
  }

  respondSessionRequest(
    args: Args<'respondSessionRequest'>,
    fingerprint?: string,
    handle?: string,
  ) {
    return this.channel.send({ type: 'respond', args, fingerprint, handle })
  }

  emitSessionEvent(args: Args<'emitSessionEvent'>) {
    return this.channel.send({ type: 'emit', args })
  }

  disconnect(topic: string) {
    this.sessions.delete(topic)
    return this.channel.send({ type: 'disconnect', topic })
  }

  close(notify: boolean) {
    this.stop(new Error('WalletConnect context closed.'))
    return this.channel.close(notify && this.startup === 'active')
  }

  private stop(error: Error) {
    this.sessions.clear()
    this.early_events.length = 0
    this.reject_ready(error)
    this.channel.stop(error)
  }

  private async start(project: string) {
    if (this.startup !== 'waiting') return
    this.startup = 'restoring'
    try {
      await this.channel.call({ type: 'init', project }, reply => {
        if (reply.type !== 'started')
          throw new Error('Expected WalletConnect sessions.')
        this.restore(reply.sessions)
      })
      if (this.channel.closed) return
      this.startup = 'active'
      for (const event of this.early_events.splice(0)) this.receive(event)
      this.resolve_ready()
    } catch (error) {
      this.stop(
        error instanceof Error
          ? error
          : new Error('WalletConnect startup failed.'),
      )
    }
  }

  private restore(sessions: RelaySession[]) {
    if (!Array.isArray(sessions) || !sessions.every(valid_session))
      throw new Error('Invalid restored WalletConnect sessions.')
    const restored = new Map(sessions.map(session => [session.topic, session]))
    if (restored.size !== sessions.length)
      throw new Error('Duplicate WalletConnect session topic.')
    this.sessions = restored
  }

  private receive(event: RelayEvent) {
    if (this.startup === 'restoring') return this.buffer(event)
    if (this.startup !== 'active' || this.channel.closed) return
    switch (event.type) {
      case 'proposal':
        if (valid_proposal(event.event))
          this.handlers.proposal(this, event.event)
        return
      case 'invalid_request':
        return this.invalid_request(event.topic, event.id, event.expiry)
      case 'request':
        return this.request(event.event, event.expiry)
      case 'session_ended':
        if (this.sessions.delete(event.topic))
          this.handlers.session_ended(this, event.topic)
        return
      case 'proposal_expired':
        if (Number.isSafeInteger(event.id))
          this.handlers.proposal_expired(this, event.id)
    }
  }

  private buffer(event: RelayEvent) {
    if (
      event.type !== 'request' &&
      event.type !== 'invalid_request' &&
      event.type !== 'session_ended'
    )
      return
    // Dropping a session_ended event could resurrect a revoked session.
    if (this.early_events.length >= 32)
      this.stop(new Error('Too many events during WalletConnect restore.'))
    else this.early_events.push(event)
  }

  private request(event: WalletKitTypes.SessionRequest, expiry: number) {
    if (!valid_request(event) || !Number.isSafeInteger(expiry)) return
    const { request } = event.params
    try {
      request.params = decode_params(request.params)
    } catch {
      return this.invalid_request(event.topic, event.id, expiry)
    }
    this.handlers.request(this, event, expiry)
  }

  private invalid_request(topic: string, id: number, expiry: number) {
    if (
      this.sessions.has(topic) &&
      Number.isSafeInteger(id) &&
      Number.isSafeInteger(expiry)
    )
      this.handlers.invalid_request(this, topic, id, expiry)
  }
}

export function open_relay(project: string, handlers: RelayHandlers) {
  return new WalletConnectRelay(project, handlers, native_transport())
}
