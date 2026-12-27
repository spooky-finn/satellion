import { Channel, invoke } from '@tauri-apps/api/core'
import { wait_for_notifications } from './relay-shutdown.ts'
import {
  ChangedRequest,
  type Operation,
  type RelayEvent,
  type RelayMessage,
  type RelayReply,
  type Transport,
} from './relay-wire.ts'

export function native_transport(): Transport {
  const context = crypto.randomUUID().replaceAll('-', '')
  return {
    open(receive) {
      const events = new Channel<RelayMessage>(receive)
      return invoke('walletconnect_host_open', { context, events })
    },
    send: command => invoke('walletconnect_host_send', { context, command }),
    dispose: () => invoke('walletconnect_host_dispose', { context }),
  }
}

interface PendingCall {
  accept(reply: RelayReply): void
  reject(error: unknown): void
}

/** IPC command IDs are local to one WebView, unrelated to dApp request IDs. */
export class RelayChannel {
  private readonly host: Transport
  private readonly pending = new Map<number, PendingCall>()
  private sequence = 0
  private opened?: Promise<void>
  private stopped?: Error
  private notifying?: Promise<void>
  private disposing?: Promise<void>

  constructor(host: Transport) {
    this.host = host
  }

  get closed() {
    return this.stopped !== undefined
  }

  open(receive: (message: RelayEvent | { type: 'ready' }) => void) {
    this.opened = this.host.open(message => {
      switch (message.type) {
        case 'ok':
        case 'started':
        case 'approved':
        case 'changed_request':
        case 'error':
          return this.reply(message)
        default:
          if (!this.stopped) receive(message)
      }
    })
    return this.opened
  }

  send(command: Exclude<Operation, { type: 'init' | 'approve' }>) {
    return this.call(command, reply => {
      if (reply.type !== 'ok')
        throw new Error('Unexpected WalletConnect reply.')
    })
  }

  call<T>(command: Operation, read: (reply: RelayReply) => T): Promise<T> {
    if (this.stopped && command.type !== 'notify')
      return Promise.reject(this.stopped)

    const id = ++this.sequence
    return new Promise((resolve, reject) => {
      this.pending.set(id, { accept: reply => resolve(read(reply)), reject })
      this.host.send({ ...command, id }).catch(() => {
        this.pending.delete(id)
        reject(new Error('Could not reach the WalletConnect host.'))
      })
    })
  }

  private reply(message: RelayReply) {
    const call = this.pending.get(message.id)
    if (!call) return
    this.pending.delete(message.id)
    if (message.type === 'changed_request')
      return call.reject(new ChangedRequest())
    if (message.type === 'error')
      return call.reject(new Error('WalletConnect relay operation failed.'))

    // Apply session changes before the next IPC event, not in a promise continuation.
    try {
      call.accept(message)
    } catch (error) {
      call.reject(error)
    }
  }

  stop(error: Error) {
    if (this.closed) return
    this.stopped = error
    this.cancel_pending()
  }

  private cancel_pending() {
    for (const call of this.pending.values()) call.reject(this.stopped)
    this.pending.clear()
  }

  close(notify: boolean) {
    // An offline close interrupts even a graceful close already in flight.
    if (!notify || this.disposing) return this.dispose()
    this.notifying ??= this.notify_and_dispose().finally(() => {
      this.notifying = undefined
    })
    return this.notifying
  }

  private async notify_and_dispose() {
    await wait_for_notifications(this.send({ type: 'notify' }))
    return this.dispose()
  }

  private dispose() {
    if (this.disposing) return this.disposing
    this.cancel_pending()
    // Native creation can still be in flight. A failed destruction must be retryable.
    this.disposing = Promise.resolve(this.opened)
      .catch(() => {})
      .then(() => this.host.dispose())
      .catch(error => {
        this.disposing = undefined
        throw error
      })
    return this.disposing
  }
}
