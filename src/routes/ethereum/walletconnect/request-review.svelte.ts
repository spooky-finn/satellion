import {
  commands,
  type WalletConnectOutcome,
  type WalletConnectRequest,
  type WalletConnectReview,
} from '../../../bindings/eth'
import { unwrap_result } from '../../../lib/handle_err'
import {
  chain_number,
  type ConnectedApp,
  type Proposal,
  type Request,
  type RequestEvent,
  request_payload,
  verified_peer,
} from './protocol'
import type { WalletConnectRelay } from './relay'
import { request_fingerprint } from './relay-wire.ts'
import { type ResponseContext, WalletConnectResponses } from './responses'

interface RequestContext extends ResponseContext {
  open: boolean
  readonly sessions: ConnectedApp[]
  readonly proposal: Proposal | undefined
}

// Preparation fetches the Rust review. Approval opens the native dialog.
// Settling hides the review while its owner sends the terminal response.
type PendingRequest = Request & {
  handle: string
  fingerprint: string
  expires_at: number
  timer: ReturnType<typeof setTimeout>
} & (
    | { phase: 'preparing'; review?: never }
    | { phase: 'settling'; expired: boolean; review?: never }
    | { phase: 'ready' | 'approving'; review: WalletConnectReview }
  )

const outside_grant = {
  code: 4100,
  message: 'Request is outside the approved session',
}
const review_busy = {
  code: -32002,
  message: 'Another request is awaiting review',
}
const invalid_params = {
  code: -32602,
  message: 'Invalid or oversized request parameters',
}
const prepare_failed = {
  code: -32000,
  message: 'Wallet could not prepare the request',
}
const approval_failed = {
  code: -32000,
  message: 'Wallet could not complete the request',
}
const rejected = { code: 4001, message: 'User rejected the request' }
const expired = { code: -32000, message: 'The dApp request expired.' }

function same_request(event: RequestEvent, current?: RequestEvent) {
  return current?.id === event.id && current.topic === event.topic
}

function session_peer(
  app: ConnectedApp,
  event: RequestEvent,
  metadata: { name: string; url: string },
) {
  const request_peer = verified_peer(event.verifyContext, metadata)
  if (
    app.verified &&
    request_peer.verified &&
    app.origin !== request_peer.origin
  )
    throw new Error('The verified dApp domain changed.')

  return {
    name: app.name,
    origin: app.origin,
    verified: app.verified && request_peer.verified,
  }
}

/** Reviews one request at a time and hands its final answer to the relay queue. */
export class WalletConnectRequests {
  private pending = $state.raw<PendingRequest>()
  private readonly responses: WalletConnectResponses

  constructor(private readonly wallet: RequestContext) {
    this.responses = new WalletConnectResponses(wallet)
  }

  get has_pending() {
    return this.pending !== undefined
  }

  get review() {
    return this.pending?.phase === 'settling' ? undefined : this.pending
  }

  get busy() {
    return (
      this.pending?.phase === 'approving' || this.pending?.phase === 'settling'
    )
  }

  reject_invalid(
    client: WalletConnectRelay,
    topic: string,
    id: number,
    expiry: number,
  ) {
    return this.responses.send_error(
      client,
      { topic, id },
      invalid_params,
      expiry,
    )
  }

  async receive(
    client: WalletConnectRelay,
    event: RequestEvent,
    expiry: number,
  ) {
    if (same_request(event, this.pending?.event)) return

    const app = this.wallet.sessions.find(
      session => session.topic === event.topic,
    )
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
      await this.responses.send_error(client, event, outside_grant, expiry)
      return
    }

    let preparing: PendingRequest | undefined
    try {
      const peer = session_peer(app, event, sdk_session.peer.metadata)
      const request = { event, peer, chain }
      const handle = crypto.randomUUID().replaceAll('-', '')
      const payload = request_payload(
        request,
        sdk_session.expiry,
        expiry,
        handle,
      )
      const fingerprint = await request_fingerprint(event)
      if (
        !this.wallet.is_current_relay(client) ||
        !this.wallet.sessions.includes(app)
      )
        return
      // A redelivery gets the cached answer and never opens a second approval.
      if (await this.responses.retry(event.topic, event.id, fingerprint)) return
      // Another request or a disconnect can arrive while the cached reply is pending.
      if (
        !this.wallet.is_current_relay(client) ||
        !this.wallet.sessions.includes(app) ||
        same_request(event, this.pending?.event)
      )
        return
      if (this.pending || this.wallet.proposal) {
        await this.responses.send_error(client, event, review_busy, expiry)
        return
      }

      preparing = this.start_review(client, request, payload, fingerprint)
      await this.prepare_native(client, preparing, payload)
    } catch (error) {
      if (
        !this.wallet.is_current_relay(client) ||
        (preparing && this.pending !== preparing)
      )
        return
      if (preparing) this.settle_request(preparing)
      this.wallet.error =
        error instanceof Error
          ? error.message
          : 'The request could not be prepared.'
      await this.responses.send_error(client, event, prepare_failed, expiry)
      if (preparing) this.finish_request(client, preparing.handle)
    }
  }

  async decide(client: WalletConnectRelay, approved: boolean) {
    const request = this.review
    if (!request || request.phase === 'approving') return
    if (approved && request.phase !== 'ready') return
    if (approved && request.expires_at * 1000 <= Date.now()) {
      await this.expire_request(client, request.handle)
      return
    }

    this.wallet.error = ''
    try {
      if (!approved) {
        this.settle_request(request)
        await this.reject_native(request.handle)
        await this.responses.send_error(
          client,
          request.event,
          rejected,
          request.expires_at,
        )
      } else if (request.phase === 'ready') {
        await this.approve(client, request)
      }
    } catch (error) {
      if (this.wallet.is_current_relay(client)) {
        this.wallet.error =
          error instanceof Error
            ? error.message
            : 'WalletConnect could not complete the request.'
      }
    } finally {
      this.finish_request(client, request.handle)
    }
  }

  private start_review(
    client: WalletConnectRelay,
    request: Request,
    payload: WalletConnectRequest,
    fingerprint: string,
  ) {
    const { handle, expires_at } = payload
    const preparing: PendingRequest = {
      ...request,
      phase: 'preparing',
      fingerprint,
      handle,
      expires_at,
      timer: setTimeout(
        () => void this.expire_request(client, handle),
        expires_at * 1000 - Date.now(),
      ),
    }
    this.wallet.error = ''
    this.pending = preparing
    this.wallet.open = true
    return preparing
  }

  private async prepare_native(
    client: WalletConnectRelay,
    preparing: PendingRequest,
    payload: WalletConnectRequest,
  ) {
    const review = await commands
      .walletconnectPrepare(payload)
      .then(unwrap_result)

    if (this.wallet.is_current_relay(client) && this.pending === preparing)
      this.pending = { ...preparing, phase: 'ready', review }
    else await this.reject_native(preparing.handle)
  }

  private clear_request() {
    clearTimeout(this.pending?.timer)
    this.pending = undefined
  }

  private settle_request(request: PendingRequest, expired = false) {
    clearTimeout(request.timer)
    this.pending = { ...request, phase: 'settling', expired, review: undefined }
  }

  private finish_request(client: WalletConnectRelay, handle: string) {
    if (this.wallet.is_current_relay(client) && this.pending?.handle === handle)
      this.clear_request()
  }

  private async expire_request(client: WalletConnectRelay, handle: string) {
    const request = this.pending
    if (
      !this.wallet.is_current_relay(client) ||
      request?.handle !== handle ||
      request.phase === 'settling'
    )
      return

    this.settle_request(request, true)
    this.wallet.error = expired.message
    await this.reject_native(handle)
    // Approval owns response delivery once it starts, including after expiry.
    if (request.phase === 'approving') return

    await this.responses.send_error(client, request.event, expired)
    this.finish_request(client, handle)
  }

  private async approve(
    client: WalletConnectRelay,
    request: PendingRequest & { review: WalletConnectReview },
  ) {
    const address = this.wallet.address
    this.pending = { ...request, phase: 'approving' }
    const outcome = await this.approve_in_wallet(client, request)
    if (
      !this.wallet.is_current_relay(client) ||
      address !== this.wallet.address ||
      !this.wallet.sessions.some(
        session => session.topic === request.event.topic,
      )
    )
      return

    this.settle_request(request)
    this.wallet.error = ''
    await this.send_outcome(client, request, outcome)
  }

  private async approve_in_wallet(
    client: WalletConnectRelay,
    request: PendingRequest,
  ): Promise<WalletConnectOutcome> {
    try {
      return await commands
        .walletconnectApprove(request.handle)
        .then(unwrap_result)
    } catch (error) {
      const current = this.pending
      if (
        current?.phase === 'settling' &&
        current.handle === request.handle &&
        current.expired
      )
        return { kind: 'expired' }

      await this.responses.send_error(
        client,
        request.event,
        approval_failed,
        request.expires_at,
      )
      throw error
    }
  }

  private send_outcome(
    client: WalletConnectRelay,
    request: PendingRequest,
    outcome: WalletConnectOutcome,
  ) {
    const { event, expires_at } = request
    switch (outcome.kind) {
      case 'rejected':
        return this.responses.send_error(client, event, rejected, expires_at)
      case 'expired':
        this.wallet.error = expired.message
        return this.responses.send_error(client, event, expired)
      case 'signature':
        return this.responses.send_result(client, request, outcome.signature)
    }
  }

  private async reject_native(handle: string) {
    await commands.walletconnectReject(handle).catch(() => {})
  }

  disconnect(topic: string) {
    this.responses.clear(topic)
    const request = this.pending
    if (request?.event.topic !== topic) return
    if (request.phase === 'approving') this.settle_request(request)
    else if (request.phase !== 'settling') this.clear_request()
  }

  reset() {
    this.responses.clear()
    this.clear_request()
  }
}
