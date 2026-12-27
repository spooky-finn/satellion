import {
  commands,
  type WalletConnectRequest,
} from '../../../bindings/walletconnect'
import { unwrap_result } from '../../../lib/handle_err'
import type { WalletConnectIntegration } from '../../../walletconnect/integration'
import * as policy from './policy'
import { WalletConnectOutcomes } from './request-outcomes.svelte'
import { request_payload } from './request-payload'

export class EthereumWalletConnect implements WalletConnectIntegration {
  readonly policy = policy
  readonly payload = request_payload
  readonly outcomes = new WalletConnectOutcomes()

  prepare(payload: WalletConnectRequest) {
    return commands.walletconnectPrepare(payload).then(unwrap_result)
  }

  async reject(handle: string) {
    await commands.walletconnectReject(handle).catch(() => {})
  }

  async approve(handle: string, address: string, chain: number) {
    const outcome = await commands
      .walletconnectApprove(handle)
      .then(unwrap_result)
    // A late warning still belongs to the approving account, even after lock.
    if (outcome.kind === 'broadcast_uncertain')
      this.outcomes.remember_broadcast({ address, chain, hash: outcome.hash })
    return outcome
  }
}
