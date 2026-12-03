import type { IWalletKit, WalletKitTypes } from '@reown/walletkit'
import type { IKeyValueStorage } from '@walletconnect/keyvaluestorage'

import {
  ChangedRequest,
  type Respond,
  request_fingerprint,
} from './relay-wire.ts'

const disconnected = { code: 6000, message: 'Wallet disconnected' }

export interface SdkRelay
  extends Pick<
    IWalletKit,
    'pair' | 'approveSession' | 'rejectSession' | 'emitSessionEvent'
  > {
  respondSessionRequest: Respond
  session: (
    topic: string,
  ) => ReturnType<IWalletKit['getActiveSessions']>[string] | undefined
  disconnect: (topic: string) => Promise<void>
  close: (notify_dapps: boolean) => Promise<void>
}

interface RelayHandlers {
  proposal: (relay: SdkRelay, event: WalletKitTypes.SessionProposal) => void
  request: (
    relay: SdkRelay,
    event: WalletKitTypes.SessionRequest,
    expiry: number,
  ) => void
  session_ended: (relay: SdkRelay, topic: string) => void
  proposal_expired: (relay: SdkRelay, id: number) => void
}

export function attach_relay(
  client: IWalletKit,
  handlers: RelayHandlers,
  lifetime: AbortController,
): SdkRelay {
  const sign_events = client.engine.signClient.events
  const on_proposal = (event: WalletKitTypes.SessionProposal) =>
    handlers.proposal(relay, event)
  const on_request = (event: WalletKitTypes.SessionRequest) => {
    const expiry = event.params.request.expiryTimestamp
    if (expiry !== undefined) {
      handlers.request(relay, event, expiry)
      return
    }

    // The SDK starts its fallback deadline before queueing the request.
    const { id, topic } = event
    const pending = client
      .getPendingSessionRequests()
      .some(request => request.id === id && request.topic === topic)
    if (pending && client.core.expirer.has(id))
      handlers.request(relay, event, client.core.expirer.get(id).expiry)
  }
  const on_session_ended = ({ topic }: { topic: string }) =>
    handlers.session_ended(relay, topic)
  const on_proposal_expired = ({ id }: { id: number }) =>
    handlers.proposal_expired(relay, id)
  const relay: SdkRelay = {
    pair: client.pair.bind(client),
    approveSession: client.approveSession.bind(client),
    rejectSession: client.rejectSession.bind(client),
    async respondSessionRequest(args, fingerprint) {
      const { topic, response } = args
      // SignClient replaces its pending entry before it deduplicates the UI
      // event. Its respond() validates only the ID and topic.
      if ('result' in response || response.error.data !== undefined) {
        if (!fingerprint) throw new ChangedRequest()
        const pending = () =>
          client.getPendingSessionRequests().find(p => p.id === response.id)
        const request = pending()
        if (!request) throw new ChangedRequest()
        const matches =
          request.topic === topic &&
          (await request_fingerprint(request).catch(() => '')) === fingerprint
        if (!matches || pending() !== request) {
          const current = pending()
          if (current?.topic === topic) {
            await client.respondSessionRequest({
              topic,
              response: {
                id: response.id,
                jsonrpc: '2.0',
                error: {
                  code: -32600,
                  message: 'Request ID reused with different details',
                },
              },
            })
          }
          throw new ChangedRequest()
        }
      }
      await client.respondSessionRequest(args)
    },
    emitSessionEvent: client.emitSessionEvent.bind(client),
    session: topic => client.getActiveSessions()[topic],
    disconnect: topic =>
      client.disconnectSession({ topic, reason: disconnected }),
    async close(notify_dapps) {
      client.off('session_proposal', on_proposal)
      client.off('session_request', on_request)
      client.off('session_delete', on_session_ended)
      sign_events.off('session_expire', on_session_ended)
      client.off('proposal_expire', on_proposal_expired)
      await close_relay(client, notify_dapps, lifetime)
    },
  }
  client.on('session_proposal', on_proposal)
  client.on('session_request', on_request)
  client.on('session_delete', on_session_ended)
  sign_events.on('session_expire', on_session_ended)
  client.on('proposal_expire', on_proposal_expired)
  return relay
}

/** Keep relay keys and sessions in memory for the current wallet context. */
class MemoryStorage implements IKeyValueStorage {
  private readonly data = new Map<string, unknown>()

  async getKeys() {
    return [...this.data.keys()]
  }

  async getEntries<T>() {
    return [...this.data.entries()] as [string, T][]
  }

  async getItem<T>(key: string) {
    return this.data.get(key) as T | undefined
  }

  async setItem<T>(key: string, value: T) {
    this.data.set(key, value)
  }

  async removeItem(key: string) {
    this.data.delete(key)
  }
}

export async function open_sdk(project_id: string, handlers: RelayHandlers) {
  const [{ Core }, { WalletKit }] = await Promise.all([
    import('@walletconnect/core'),
    import('@reown/walletkit'),
  ])
  const core = new Core({
    projectId: project_id,
    storage: new MemoryStorage(),
    telemetryEnabled: false,
    logger: 'silent',
  })
  // Core 2.25.0 skips the telemetry opt-out in its startup event. WalletKit
  // calls this hook during initialization, before it accepts any pairing.
  core.eventClient.init = async () => {}
  // SignClient 2.25.0 also puts string results, including signatures, in its
  // optional plaintext transaction metadata. Publish only the encrypted payload.
  const publish = core.relayer.publish.bind(core.relayer)
  core.relayer.publish = (topic, message, options) => {
    const { tvf, ...relayOptions } = options ?? {}
    return publish(topic, message, relayOptions)
  }
  const client = await WalletKit.init({
    core,
    metadata: {
      name: 'Satellion',
      description: 'Satellion Ethereum wallet',
      url: 'https://github.com/spooky-finn/satellion',
      icons: [],
    },
  })
  return attach_relay(client, handlers, new AbortController())
}

async function close_relay(
  client: IWalletKit,
  notify_dapps: boolean,
  lifetime: AbortController,
) {
  try {
    if (notify_dapps) {
      const sessions = Object.keys(client.getActiveSessions())
      const disconnecting = Promise.allSettled(
        sessions.map(topic =>
          client.disconnectSession({ topic, reason: disconnected }),
        ),
      )
      let timer: ReturnType<typeof setTimeout> | undefined
      const deadline = new Promise<void>(resolve => {
        timer = setTimeout(resolve, 1500)
      })
      await Promise.race([disconnecting, deadline])
      clearTimeout(timer)
    }
  } finally {
    lifetime.abort()
    client.core.heartbeat.stop()
    await client.core.relayer.transportClose().catch(() => {})
  }
}
