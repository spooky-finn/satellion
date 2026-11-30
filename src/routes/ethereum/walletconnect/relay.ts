import type { IWalletKit, WalletKitTypes } from '@reown/walletkit'
import { Channel, invoke } from '@tauri-apps/api/core'
import {
  ChangedRequest,
  decode_params,
  type Operation,
  type RelayMessage,
  type RelaySession,
  type Respond,
  type Transport,
  valid_proposal,
  valid_request,
  valid_session,
} from './relay-wire.ts'

export interface WalletConnectRelay
  extends Pick<IWalletKit, 'pair' | 'rejectSession' | 'emitSessionEvent'> {
  respondSessionRequest: Respond
  readonly ready: Promise<void>
  approveSession(
    args: Parameters<IWalletKit['approveSession']>[0],
  ): Promise<RelaySession>
  session(topic: string): RelaySession | undefined
  disconnect(topic: string): Promise<void>
  close(notify: boolean): Promise<void>
}

interface Handlers {
  proposal(
    relay: WalletConnectRelay,
    event: WalletKitTypes.SessionProposal,
  ): void
  request(
    relay: WalletConnectRelay,
    event: WalletKitTypes.SessionRequest,
    expiry: number,
  ): void
  invalid_request(
    relay: WalletConnectRelay,
    topic: string,
    id: number,
    expiry: number,
  ): void
  session_ended(relay: WalletConnectRelay, topic: string): void
  proposal_expired(relay: WalletConnectRelay, id: number): void
}

interface Call {
  approve: boolean
  resolve(session?: RelaySession): void
  reject(err: Error): void
}

export function create_relay(
  project: string,
  handlers: Handlers,
  host: Transport,
): WalletConnectRelay {
  let closing = false
  let initialized = false
  let handshake = false
  let sequence = 0
  let disposing: Promise<void> | undefined
  let graceful: Promise<void> | undefined
  const inactive = new Error('WalletConnect context closed.')
  const requests = new Map<number, Call>()
  const sessions = new Map<string, RelaySession>()
  let started!: () => void
  let failed!: (e: Error) => void
  const ready = new Promise<void>((resolve, reject) => {
    started = resolve
    failed = reject
  })

  function call(cmd: Operation): Promise<RelaySession | undefined> {
    if (closing && cmd.type !== 'notify') return Promise.reject(inactive)
    const id = ++sequence
    return new Promise((resolve, reject) => {
      requests.set(id, { approve: cmd.type === 'approve', resolve, reject })
      host.send({ ...cmd, id }).catch(() => {
        requests.delete(id)
        reject(new Error('Could not reach the WalletConnect host.'))
      })
    })
  }

  function dispose() {
    if (!disposing) {
      for (const pending of requests.values()) pending.reject(inactive)
      requests.clear()
      failed(inactive)
      // Native creation can still be in flight. The SDK can only start after
      // the handshake and a retired context ignores that handshake.
      disposing = opened
        .catch(() => {})
        .then(() => host.dispose())
        .catch(error => {
          disposing = undefined // Retry destruction before allowing a successor.
          throw error
        })
    }
    return disposing
  }

  function receive(msg: RelayMessage) {
    switch (msg.type) {
      case 'ready':
        if (closing || handshake) return
        handshake = true
        void call({ type: 'init', project }).then(() => {
          initialized = true
          started()
        }, failed)
        return
      case 'ok':
      case 'approved':
      case 'changed_request':
      case 'error': {
        const pending = requests.get(msg.id)
        if (!pending) return
        requests.delete(msg.id)
        if (msg.type === 'changed_request') {
          pending.reject(new ChangedRequest())
        } else if (
          msg.type === 'error' ||
          (msg.type === 'approved') !== pending.approve
        ) {
          pending.reject(new Error('WalletConnect relay operation failed.'))
        } else if (msg.type === 'approved') {
          if (
            closing ||
            !valid_session(msg.session) ||
            sessions.has(msg.session.topic)
          )
            pending.reject(new Error('Invalid WalletConnect session.'))
          else {
            sessions.set(msg.session.topic, msg.session)
            pending.resolve(msg.session)
          }
        } else pending.resolve()
        return
      }
    }
    if (closing || !initialized) return
    switch (msg.type) {
      case 'proposal':
        if (valid_proposal(msg.event)) handlers.proposal(relay, msg.event)
        return
      case 'invalid_request':
        if (
          sessions.has(msg.topic) &&
          Number.isSafeInteger(msg.id) &&
          Number.isSafeInteger(msg.expiry)
        )
          handlers.invalid_request(relay, msg.topic, msg.id, msg.expiry)
        return
      case 'request':
        if (!valid_request(msg.event) || !Number.isSafeInteger(msg.expiry))
          return
        try {
          msg.event.params.request.params = decode_params(
            msg.event.params.request.params,
          )
        } catch {
          if (sessions.has(msg.event.topic))
            handlers.invalid_request(
              relay,
              msg.event.topic,
              msg.event.id,
              msg.expiry,
            )
          return
        }
        handlers.request(relay, msg.event, msg.expiry)
        return
      case 'session_ended':
        if (sessions.delete(msg.topic)) handlers.session_ended(relay, msg.topic)
        return
      case 'proposal_expired':
        if (Number.isSafeInteger(msg.id))
          handlers.proposal_expired(relay, msg.id)
    }
  }

  const relay: WalletConnectRelay = {
    ready,
    pair: async args => {
      await call({ type: 'pair', args })
    },
    approveSession: async args => {
      const session = await call({ type: 'approve', args })
      if (!session) throw new Error('Missing approved session.')
      return session
    },
    rejectSession: async args => {
      await call({ type: 'reject', args })
    },
    respondSessionRequest: async (args, fingerprint, handle) => {
      await call({ type: 'respond', args, fingerprint, handle })
    },
    emitSessionEvent: async args => {
      await call({ type: 'emit', args })
    },
    session: topic => sessions.get(topic),
    async disconnect(topic) {
      sessions.delete(topic)
      await call({ type: 'disconnect', topic })
    },
    close(notify) {
      closing = true
      sessions.clear()
      if (!notify || !initialized || disposing) return dispose()
      if (!graceful) {
        let timer: ReturnType<typeof setTimeout>
        const limit = new Promise<void>(resolve => {
          timer = setTimeout(resolve, 1500)
        })
        graceful = Promise.race([call({ type: 'notify' }), limit])
          .catch(() => {})
          .then(() => {
            clearTimeout(timer)
            return dispose()
          })
          .finally(() => {
            graceful = undefined
          })
      }
      return graceful
    },
  }
  const opened = host.open(receive)
  void opened.catch(failed)
  return relay
}

export function open_relay(project: string, handlers: Handlers) {
  const context = crypto.randomUUID().replaceAll('-', '')
  return create_relay(project, handlers, {
    open(receive) {
      const events = new Channel<RelayMessage>(receive)
      return invoke('walletconnect_host_open', { context, events })
    },
    send: command => invoke('walletconnect_host_send', { context, command }),
    dispose: () => invoke('walletconnect_host_dispose', { context }),
  })
}
