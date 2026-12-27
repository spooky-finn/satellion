import {
  type IWalletKit,
  WalletKit,
  type WalletKitTypes,
} from '@reown/walletkit'
import { Core, RELAYER_EVENTS } from '@walletconnect/core'
import { wait_for_notifications } from './relay-shutdown.ts'
import {
  type Args,
  ChangedRequest,
  forward_request,
  type PostMessage,
  type RelayCommand,
  type RelayEvent,
  type RelayProfile,
  type RelaySession,
  request_fingerprint,
} from './relay-wire.ts'
import { MemoryStorage } from './sdk-storage.ts'

type Init = Extract<RelayCommand, { type: 'init' }>

function summarize({
  topic,
  expiry,
  namespaces,
  peer,
}: RelaySession): RelaySession {
  const { name, url } = peer.metadata
  return { topic, expiry, namespaces, peer: { metadata: { name, url } } }
}

/** The isolated host exposes commands and session summaries, never the SDK client. */
export class SdkRelay {
  private readonly client: IWalletKit
  private readonly storage: MemoryStorage
  private readonly post: PostMessage

  constructor(client: IWalletKit, storage: MemoryStorage, post: PostMessage) {
    this.client = client
    this.storage = storage
    this.post = post
    client.on('session_proposal', this.on_proposal)
    client.on('session_request', this.on_request)
    client.on('session_delete', this.on_session_ended)
    client.on('proposal_expire', this.on_proposal_expired)
    client.engine.signClient.events.on('session_expire', this.on_session_ended)
    client.core.relayer.on(RELAYER_EVENTS.message, this.on_message)
  }

  sessions() {
    return Object.values(this.client.getActiveSessions()).map(summarize)
  }

  async dispatch(command: Exclude<RelayCommand, Init>) {
    switch (command.type) {
      case 'pair':
        await this.client.pair(command.args)
        break
      case 'approve':
        return this.approve(command.id, command.args)
      case 'reject':
        await this.client.rejectSession(command.args)
        break
      case 'respond':
        await this.respond(command.args, command.fingerprint)
        break
      case 'emit':
        await this.client.emitSessionEvent(command.args)
        break
      case 'disconnect':
        await this.disconnect(command.topic)
        break
      case 'notify':
        await this.close(true)
        break
    }
    await this.post({ type: 'ok', id: command.id })
  }

  private async approve(id: number, args: Args<'approveSession'>) {
    const session = await this.client.approveSession(args)
    try {
      const topics = Object.keys(this.client.getActiveSessions())
      await this.post({
        type: 'approved',
        id,
        session: summarize(session),
        storage: this.storage.checkpoint(topics),
      })
    } catch (error) {
      // The wallet never learned the topic, so it cannot undo this approval.
      await this.disconnect(session.topic).catch(() => {})
      throw error
    }
  }

  /** SignClient checks ID and topic, but can replace a queued request silently. */
  private async respond(
    args: Args<'respondSessionRequest'>,
    fingerprint?: string,
  ) {
    const { topic, response } = args
    if ('error' in response && response.error.data === undefined)
      return this.client.respondSessionRequest(args)

    const pending = () =>
      this.client.getPendingSessionRequests().find(p => p.id === response.id)
    const request = pending()
    if (!fingerprint || !request) throw new ChangedRequest()
    const matches =
      request.topic === topic &&
      (await request_fingerprint(request).catch(() => '')) === fingerprint

    // Hashing yields to the SDK. Recheck identity immediately before sending any
    // signature or transaction hash, with no intervening await.
    const current = pending()
    if (matches && current === request)
      return this.client.respondSessionRequest(args)
    if (current?.topic === topic) {
      await this.client.respondSessionRequest({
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

  private emit(event: RelayEvent) {
    void this.post(event).catch(() => {})
  }

  private readonly on_message = ({ topic }: { topic: string }) => {
    if (this.client.getActiveSessions()[topic])
      this.emit({ type: 'diagnostic', stage: 'relay_message' })
  }

  private readonly on_proposal = (event: WalletKitTypes.SessionProposal) =>
    this.emit({ type: 'proposal', event })

  private readonly on_proposal_expired = ({ id }: { id: number }) =>
    this.emit({ type: 'proposal_expired', id })

  private readonly on_session_ended = ({ topic }: { topic: string }) =>
    this.emit({ type: 'session_ended', topic })

  private readonly on_request = (event: WalletKitTypes.SessionRequest) => {
    this.emit({ type: 'diagnostic', stage: 'sdk_request' })
    const { expiryTimestamp } = event.params.request
    const expiry =
      expiryTimestamp === undefined
        ? this.pending_expiry(event)
        : expiryTimestamp
    if (expiry !== undefined)
      void forward_request(event, expiry, this.post).catch(() => {})
  }

  private pending_expiry({ id, topic }: WalletKitTypes.SessionRequest) {
    // The SDK starts its fallback deadline before queueing the request.
    const pending = this.client
      .getPendingSessionRequests()
      .some(request => request.id === id && request.topic === topic)
    const { expirer } = this.client.core
    if (pending && expirer.has(id)) return expirer.get(id).expiry
  }

  private disconnect(topic: string) {
    return this.client.disconnectSession({
      topic,
      reason: { code: 6000, message: 'Wallet disconnected' },
    })
  }

  async close(notify_dapps: boolean) {
    const { client } = this
    client.off('session_proposal', this.on_proposal)
    client.off('session_request', this.on_request)
    client.off('session_delete', this.on_session_ended)
    client.off('proposal_expire', this.on_proposal_expired)
    client.engine.signClient.events.off('session_expire', this.on_session_ended)
    client.core.relayer.off(RELAYER_EVENTS.message, this.on_message)
    try {
      if (notify_dapps) {
        const topics = Object.keys(client.getActiveSessions())
        await wait_for_notifications(
          Promise.allSettled(topics.map(topic => this.disconnect(topic))),
        )
      }
    } finally {
      client.core.heartbeat.stop()
      await client.core.relayer.transportClose().catch(() => {})
    }
  }
}

/** Install the privacy safeguards before WalletKit can start the relayer. */
function configure_core(
  project: string,
  storage: MemoryStorage,
  post: PostMessage,
) {
  const core = new Core({
    projectId: project,
    storage,
    telemetryEnabled: false,
    logger: 'silent',
  })
  // Core 2.25.0 skips the telemetry opt-out in its startup event.
  core.eventClient.init = async () => {}
  const verify = core.verify.resolve.bind(core.verify)
  core.verify.resolve = async params => {
    void post({ type: 'diagnostic', stage: 'verify_started' }).catch(() => {})
    try {
      return await verify(params)
    } finally {
      void post({ type: 'diagnostic', stage: 'verify_finished' }).catch(
        () => {},
      )
    }
  }
  // SignClient 2.25.0 puts string results, including signatures, in optional
  // plaintext transaction metadata. Publish only the encrypted payload.
  const publish = core.relayer.publish.bind(core.relayer)
  core.relayer.publish = (topic, message, options) => {
    const { tvf, ...relayOptions } = options ?? {}
    return publish(topic, message, relayOptions)
  }
  return core
}

export async function open_sdk(
  init: Init,
  post: PostMessage,
  profile: RelayProfile,
) {
  const storage = new MemoryStorage(profile, init.storage, init.topics)
  const client = await WalletKit.init({
    core: configure_core(init.project, storage, post),
    metadata: {
      name: 'Satellion',
      description: profile.description,
      url: 'https://github.com/spooky-finn/satellion',
      icons: [],
    },
  })
  return new SdkRelay(client, storage, post)
}
