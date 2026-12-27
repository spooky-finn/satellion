import { Channel, invoke } from '@tauri-apps/api/core'
import type { SdkRelay } from './relay-sdk'
import {
  ChangedRequest,
  type PostMessage,
  type RelayCommand,
  type RelayProfile,
} from './relay-wire.ts'

const post: PostMessage = message =>
  invoke('walletconnect_host_message', { message })

/** One native channel and one WalletKit instance per isolated WebView. */
export class RelayHost {
  private readonly profile: RelayProfile
  private sdk?: SdkRelay

  constructor(profile: RelayProfile) {
    this.profile = profile
  }

  listen() {
    const channel = new Channel<RelayCommand>(command => {
      void this.receive(command).catch(() => {})
    })
    return invoke('walletconnect_host_listen', { channel })
  }

  private async receive(command: RelayCommand) {
    try {
      if (command.type === 'init') {
        if (this.sdk) throw new Error('Already initialized')
        // Only Rust can send init, after authenticating this WebView.
        const { open_sdk } = await import('./relay-sdk.ts')
        this.sdk = await open_sdk(command, post, this.profile)
        await post({
          type: 'started',
          id: command.id,
          sessions: this.sdk.sessions(),
        })
        return
      }

      const sdk = this.sdk
      if (!sdk) throw new Error('Inactive host')
      // Stop accepting commands before waiting for dApp notifications.
      if (command.type === 'notify') this.sdk = undefined
      await sdk.dispatch(command)
    } catch (error) {
      await post({
        type: error instanceof ChangedRequest ? 'changed_request' : 'error',
        id: command.id,
      })
    }
  }
}
