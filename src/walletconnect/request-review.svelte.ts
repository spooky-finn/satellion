import type {
  WalletConnectOutcome,
  WalletConnectRequest,
  WalletConnectReview,
} from '../bindings/walletconnect'
import type { OutcomeContext, WalletConnectIntegration } from './integration'
import type { ConnectedApp, Proposal, Request, RequestEvent } from './protocol'
import type { WalletConnectRelay } from './relay/relay'
import { request_fingerprint } from './relay/relay-wire.ts'
import { expired, rejected, WalletConnectResponses } from './responses'

interface RequestContext extends OutcomeContext {
  open: boolean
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

function preparation_error(error: unknown) {
  return error instanceof Error
    ? error.message
    : 'The request could not be prepared.'
}

function same_request(event: RequestEvent, current?: RequestEvent) {
  return current?.id === event.id && current.topic === event.topic
}

/** Reviews one request at a time and hands its final answer to the relay queue. */
export class WalletConnectRequests {
  private pending = $state.raw<PendingRequest>()
  private readonly responses: WalletConnectResponses

  constructor(
    private readonly wallet: RequestContext,
    private readonly integration: WalletConnectIntegration,
  ) {
    this.responses = new WalletConnectResponses(wallet)
  }

  get has_pending() {
    return this.pending !== undefined
  }

  get review() {
    const request = this.pending
    if (!request || request.phase === 'settling') return undefined
    const { chain, peer, review, event } = request
    return { chain, peer, review, method: event.params.request.method }
  }

  get busy() {
    return (
      this.pending?.phase === 'approving' || this.pending?.phase === 'settling'
    )
  }

  private session(topic: string) {
    return this.wallet.sessions.find(app => app.topic === topic)
  }

  reject_invalid(
    client: WalletConnectRelay,
    topic: string,
    id: number,
    expiry: number,
  ) {
    this.show_rejection(client, topic, invalid_params.message)
    return this.responses.send_error(
      client,
      { topic, id },
      invalid_params,
      Math.min(expiry, this.session(topic)?.expires_at ?? 0),
    )
  }

  async receive(
    client: WalletConnectRelay,
    event: RequestEvent,
    expiry: number,
  ) {
    if (same_request(event, this.pending?.event)) return

    const app = this.session(event.topic)
    const sdk_session = client.session(event.topic)
    // An SDK session extension cannot extend the permission the user granted.
    const deadline = Math.min(expiry, app?.expires_at ?? 0)
    if (!app || !sdk_session || !app.allows(event)) {
      this.show_rejection(client, event.topic, outside_grant.message)
      await this.responses.send_error(client, event, outside_grant, deadline)
      return
    }

    let request: Request
    let payload: WalletConnectRequest
    let fingerprint: string
    try {
      const peer = app.request_peer(event, sdk_session.peer.metadata)
      request = { event, peer, chain: app.chain }
      const handle = crypto.randomUUID().replaceAll('-', '')
      payload = this.integration.payload(
        request,
        sdk_session.expiry,
        deadline,
        handle,
      )
      fingerprint = await request_fingerprint(event)
      if (!this.session_current(client, app)) return
      // Redelivery belongs to the response cache, never to native approval.
      if (await this.responses.retry(event.topic, event.id, fingerprint)) return
    } catch (error) {
      if (!this.session_current(client, app)) return
      this.show_rejection(client, event.topic, preparation_error(error))
      return this.responses.send_error(client, event, prepare_failed, deadline)
    }

    // Both hashing and cache lookup yield. Claim the review slot synchronously.
    if (
      !this.session_current(client, app) ||
      same_request(event, this.pending?.event)
    )
      return
    if (this.pending || this.wallet.proposal)
      return this.responses.send_error(client, event, review_busy, deadline)

    const preparing = this.start_review(client, request, payload, fingerprint)
    await this.prepare_native(client, preparing, payload)
  }

  private session_current(client: WalletConnectRelay, app: ConnectedApp) {
    return (
      this.wallet.is_current_relay(client) && this.wallet.sessions.includes(app)
    )
  }

  private show_rejection(
    client: WalletConnectRelay,
    topic: string,
    message: string,
  ) {
    if (
      this.wallet.is_current_relay(client) &&
      !this.pending &&
      !this.wallet.proposal &&
      (this.session(topic)?.expires_at ?? 0) * 1000 > Date.now()
    ) {
      this.wallet.error = message
      this.wallet.open = true
    }
  }

  async decide(client: WalletConnectRelay, approved: boolean) {
    const request = this.pending
    if (
      !request ||
      request.phase === 'settling' ||
      request.phase === 'approving'
    )
      return
    if (approved && request.phase !== 'ready') return
    if (approved && request.expires_at * 1000 <= Date.now()) {
      await this.expire_request(client, request.handle)
      return
    }

    this.wallet.error = ''
    try {
      if (!approved) {
        this.settle_request(request)
        await this.integration.reject(request.handle)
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
    this.integration.outcomes.clear_result()
    this.pending = preparing
    this.wallet.open = true
    return preparing
  }

  private async prepare_native(
    client: WalletConnectRelay,
    preparing: PendingRequest,
    payload: WalletConnectRequest,
  ) {
    try {
      const review = await this.integration.prepare(payload)
      if (!this.wallet.is_current_relay(client) || this.pending !== preparing) {
        // Cancellation can reach Rust before preparation finishes.
        await this.integration.reject(preparing.handle)
        return
      }
      this.pending = { ...preparing, phase: 'ready', review }
    } catch (error) {
      if (!this.wallet.is_current_relay(client) || this.pending !== preparing)
        return
      this.settle_request(preparing)
      this.wallet.error = preparation_error(error)
      await this.responses.send_error(
        client,
        preparing.event,
        prepare_failed,
        preparing.expires_at,
      )
      this.finish_request(client, preparing.handle)
    }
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
    await this.integration.reject(handle)
    // Approval owns response delivery once it starts, including after expiry.
    if (request.phase === 'approving') return

    await this.responses.send_error(client, request.event, expired)
    this.finish_request(client, handle)
  }

  private async approve(
    client: WalletConnectRelay,
    request: PendingRequest & { review: WalletConnectReview },
  ) {
    const address = this.wallet.address.toLowerCase()
    this.pending = { ...request, phase: 'approving' }
    const outcome = await this.approve_in_wallet(client, request, address)
    if (
      !this.wallet.is_current_relay(client) ||
      address !== this.wallet.address.toLowerCase() ||
      !this.session(request.event.topic)
    )
      return

    this.settle_request(request)
    this.wallet.error = ''
    await this.integration.outcomes.send(
      this.wallet,
      this.responses,
      client,
      request,
      outcome,
    )
  }

  private async approve_in_wallet(
    client: WalletConnectRelay,
    request: PendingRequest,
    address: string,
  ): Promise<WalletConnectOutcome> {
    try {
      return await this.integration.approve(
        request.handle,
        address,
        request.chain,
      )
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
    this.integration.outcomes.clear_result()
  }
}
