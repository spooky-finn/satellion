import type { IWalletKit, WalletKitTypes } from '@reown/walletkit'
import type { IKeyValueStorage } from '@walletconnect/keyvaluestorage'

const disconnected = { code: 6000, message: 'Wallet disconnected' }

export interface WalletConnectRelay
  extends Pick<
    IWalletKit,
    | 'pair'
    | 'approveSession'
    | 'rejectSession'
    | 'respondSessionRequest'
    | 'emitSessionEvent'
  > {
  session: (
    topic: string,
  ) => ReturnType<IWalletKit['getActiveSessions']>[string] | undefined
  disconnect: (topic: string) => Promise<void>
  close: (notify_dapps: boolean) => Promise<void>
}

interface RelayHandlers {
  proposal: (
    relay: WalletConnectRelay,
    event: WalletKitTypes.SessionProposal,
  ) => void
  request: (
    relay: WalletConnectRelay,
    event: WalletKitTypes.SessionRequest,
    expiry: number,
  ) => void
  session_ended: (relay: WalletConnectRelay, topic: string) => void
  proposal_expired: (relay: WalletConnectRelay, id: number) => void
}

export function attach_relay(
  client: IWalletKit,
  handlers: RelayHandlers,
  lifetime: AbortController,
): WalletConnectRelay {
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
  const on_authenticate = ({ id }: { id: number }) => {
    void client
      .rejectSessionAuthenticate({
        id,
        reason: {
          code: 5101,
          message: 'WalletConnect authentication is unsupported',
        },
      })
      .catch(() => {})
  }

  const relay: WalletConnectRelay = {
    pair: client.pair.bind(client),
    approveSession: client.approveSession.bind(client),
    rejectSession: client.rejectSession.bind(client),
    respondSessionRequest: client.respondSessionRequest.bind(client),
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
      client.off('session_authenticate', on_authenticate)
      await close_relay(client, notify_dapps, lifetime)
    },
  }
  client.on('session_proposal', on_proposal)
  client.on('session_request', on_request)
  client.on('session_delete', on_session_ended)
  sign_events.on('session_expire', on_session_ended)
  client.on('proposal_expire', on_proposal_expired)
  client.on('session_authenticate', on_authenticate)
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

export async function open_relay(
  project_id: string,
  signal: AbortSignal,
  handlers: RelayHandlers,
) {
  const [{ Core }, { WalletKit }] = await Promise.all([
    import('@walletconnect/core'),
    import('@reown/walletkit'),
  ])
  if (signal.aborted) return

  const core = new Core({
    projectId: project_id,
    storage: new MemoryStorage(),
    customStoragePrefix: crypto.randomUUID(),
    telemetryEnabled: false,
    logger: 'silent',
  })

  // The SDK retains its network listener after transportClose(). It checks
  // online state before opening a socket, including on automatic reconnects.
  const lifetime = new AbortController()
  let attached = false
  const ensure_active = () => {
    lifetime.signal.throwIfAborted()
    // During graceful retirement, use the existing connection for notices.
    if (!attached || !core.relayer.connected) signal.throwIfAborted()
  }
  const confirm_online = core.relayer.confirmOnlineStateOrThrow.bind(
    core.relayer,
  )
  core.relayer.confirmOnlineStateOrThrow = async () => {
    ensure_active()
    await confirm_online()
    ensure_active()
  }

  try {
    const client = await WalletKit.init({
      core,
      metadata: {
        name: 'Satellion',
        description: 'Satellion Ethereum wallet',
        url: 'https://github.com/spooky-finn/satellion',
        icons: [],
      },
    })
    if (signal.aborted) {
      await close_relay(client, false, lifetime)
      return
    }
    const relay = attach_relay(client, handlers, lifetime)
    attached = true
    return relay
  } catch {
    lifetime.abort()
    core.heartbeat.stop()
    await core.relayer.transportClose().catch(() => {})
    throw new Error('Could not connect to the WalletConnect relay.')
  }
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
