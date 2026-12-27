import {
  commands,
  type WalletConnectOutcome,
} from '../../../bindings/walletconnect'
import { unwrap_result } from '../../../lib/handle_err'
import type {
  OutcomeContext,
  UncertainBroadcast,
} from '../../../walletconnect/integration'
import type { WalletConnectRelay } from '../../../walletconnect/relay/relay'
import {
  expired,
  type ReviewedRequest,
  rejected,
  type WalletConnectResponses,
} from '../../../walletconnect/responses'
import { mainnet } from './policy'

/** Maps a completed wallet operation to its UI result and one terminal reply.
 * Only the response queue retries delivery and runs post-publication effects. */
export class WalletConnectOutcomes {
  private submitted = $state.raw<{ readonly hash: string }>()
  private uncertain = $state.raw<readonly UncertainBroadcast[]>([])

  get result() {
    return this.submitted
  }

  clear_result() {
    this.submitted = undefined
  }

  uncertain_broadcasts(address: string) {
    return this.uncertain.filter(entry => entry.address === address)
  }

  /** Unlike a success banner, a warning survives a reset of the approving account. */
  remember_broadcast(broadcast: UncertainBroadcast) {
    const { address, chain, hash } = broadcast
    const others = this.uncertain.filter(
      entry =>
        entry.address !== address ||
        entry.chain !== chain ||
        entry.hash !== hash,
    )
    this.uncertain = [broadcast, ...others].slice(0, 16)
  }

  send(
    wallet: OutcomeContext,
    responses: WalletConnectResponses,
    client: WalletConnectRelay,
    request: ReviewedRequest,
    outcome: WalletConnectOutcome,
  ) {
    const { event, expires_at, handle } = request
    switch (outcome.kind) {
      case 'rejected':
        return responses.send_error(client, event, rejected, expires_at)
      case 'expired':
        wallet.error = expired.message
        return responses.send_error(client, event, expired)
      case 'signature':
        return responses.send_result(client, request, outcome.signature)
      case 'submitted':
        this.submitted = { hash: outcome.hash }
        return responses.send_result(client, request, outcome.hash, {
          run: () =>
            commands
              .walletconnectPublication(
                event.topic,
                String(event.id),
                handle,
                true,
              )
              .then(unwrap_result),
          failure: 'Could not record relay publication.',
        })
      case 'broadcast_uncertain':
        wallet.error = outcome.message
        return responses.send_error(
          client,
          event,
          {
            code: -32000,
            message:
              'Transaction may have been broadcast. Check the hash before retrying.',
            data: outcome.hash,
          },
          expires_at,
          request,
        )
      case 'chain_switched':
        return responses.send_result(client, request, null, {
          run: () =>
            this.emit_chain_changed(wallet, client, event.topic, outcome.chain),
          failure: 'The relay could not publish the session event.',
        })
    }
  }

  private async emit_chain_changed(
    wallet: OutcomeContext,
    client: WalletConnectRelay,
    topic: string,
    chain: number,
  ) {
    const session = wallet.sessions.find(app => app.topic === topic)
    if (!session?.allows_event(chain, 'chainChanged')) return
    await client.emitSessionEvent({
      topic,
      chainId: mainnet,
      event: { name: 'chainChanged', data: '0x1' },
    })
  }
}
