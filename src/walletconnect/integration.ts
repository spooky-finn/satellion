import type {
  WalletConnectOutcome,
  WalletConnectRequest,
  WalletConnectReview,
} from '../bindings/walletconnect'
import type { ConnectedApp, Request, WalletConnectPolicy } from './protocol'
import type { WalletConnectRelay } from './relay/relay'
import type {
  ResponseContext,
  ReviewedRequest,
  WalletConnectResponses,
} from './responses'

export interface OutcomeContext extends ResponseContext {
  readonly sessions: readonly ConnectedApp[]
}

export interface UncertainBroadcast {
  readonly address: string
  readonly chain: number
  readonly hash: string
}

/** One integration per wallet. Only the request owner can publish an outcome. */
export interface WalletConnectIntegration {
  readonly policy: WalletConnectPolicy
  payload(
    request: Request,
    session_expiry: number,
    deadline: number,
    handle: string,
  ): WalletConnectRequest
  prepare(payload: WalletConnectRequest): Promise<WalletConnectReview>
  reject(handle: string): Promise<void>
  approve(
    handle: string,
    address: string,
    chain: number,
  ): Promise<WalletConnectOutcome>
  readonly outcomes: {
    readonly result: { readonly hash: string } | undefined
    clear_result(): void
    uncertain_broadcasts(address: string): readonly UncertainBroadcast[]
    send(
      wallet: OutcomeContext,
      responses: WalletConnectResponses,
      client: WalletConnectRelay,
      request: ReviewedRequest,
      outcome: WalletConnectOutcome,
    ): Promise<void>
  }
}
