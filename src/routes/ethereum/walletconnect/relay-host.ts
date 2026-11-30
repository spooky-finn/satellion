import { Channel, invoke } from '@tauri-apps/api/core'
import type { SdkRelay } from './relay-sdk'
import {
  type RelayCommand,
  type RelayMessage,
  encode_params,
} from './relay-wire'

const post = (message: RelayMessage) =>
  invoke<void>('walletconnect_host_message', { message })
let sdk: SdkRelay | undefined

async function handle(cmd: RelayCommand) {
  const { id } = cmd
  if (cmd.type === 'init') {
    if (sdk) throw new Error('Already initialized')
    const { open_sdk } = await import('./relay-sdk')
    sdk = await open_sdk(cmd.project, {
      proposal: (_, event) => {
        void post({ type: 'proposal', event }).catch(() => {})
      },
      request: (_, event, expiry) => {
        const { request } = event.params
        try {
          const params = encode_params(request.params ?? [])
          void post({
            type: 'request',
            expiry,
            event: {
              ...event,
              params: { ...event.params, request: { ...request, params } },
            },
          }).catch(() => {})
        } catch {
          void sdk
            ?.respondSessionRequest({
              topic: event.topic,
              response: {
                id: event.id,
                jsonrpc: '2.0',
                error: { code: -32602, message: 'Invalid request parameters' },
              },
            })
            .catch(() => {})
        }
      },
      session_ended: (_, topic) => {
        void post({ type: 'session_ended', topic }).catch(() => {})
      },
      proposal_expired: (_, id) => {
        void post({ type: 'proposal_expired', id }).catch(() => {})
      },
    })
  } else {
    if (!sdk) throw new Error('Inactive host')
    switch (cmd.type) {
      case 'pair':
        await sdk.pair(cmd.args)
        break
      case 'approve': {
        const {
          topic,
          expiry,
          namespaces,
          peer: {
            metadata: { name, url },
          },
        } = await sdk.approveSession(cmd.args)
        return post({
          type: 'approved',
          id,
          session: {
            topic,
            expiry,
            namespaces,
            peer: { metadata: { name, url } },
          },
        })
      }
      case 'reject':
        await sdk.rejectSession(cmd.args)
        break
      case 'respond':
        await sdk.respondSessionRequest(cmd.args)
        break
      case 'emit':
        await sdk.emitSessionEvent(cmd.args)
        break
      case 'disconnect':
        await sdk.disconnect(cmd.topic)
        break
      case 'notify':
        await sdk.close(true)
        break
    }
  }
  await post({ type: 'ok', id })
}
const channel = new Channel<RelayCommand>(cmd => {
  void handle(cmd)
    .catch(() => post({ type: 'error', id: cmd.id }))
    .catch(() => {})
})
// Rust authenticates the WebView before it allows any SDK code to load.
void invoke('walletconnect_host_listen', { channel }).catch(() => {})
