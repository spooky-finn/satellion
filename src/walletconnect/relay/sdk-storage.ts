import type { IKeyValueStorage } from '@walletconnect/keyvaluestorage'

import { type RelayProfile, valid_session } from './relay-wire.ts'

// Core and SignClient 2.25 private storage layout. Keep in sync with
// src-tauri/walletconnect/src/storage.rs when upgrading the SDK.
const sessions_key = 'wc@2:client:0.3//session'
const keys_key = 'wc@2:core:0.3//keychain'
const pairings_key = 'wc@2:core:0.3//pairing'
const subscriptions_key = 'wc@2:core:0.3//subscription'
const expirations_key = 'wc@2:core:0.3//expirer'

function record(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
}

function rows(value: unknown): Record<string, unknown>[] {
  return Array.isArray(value) ? value.filter(record) : []
}

/**
 * Checkpoint only live connections, never queued requests, proposals or history.
 * Filter again before Core starts: Rust may have revoked or expired grants since
 * the checkpoint, and Core restores subscriptions independently of SignClient.
 */
export function connection_snapshot(
  storage: Record<string, unknown>,
  allowed_topics: string[],
  profile: RelayProfile,
): Record<string, unknown> {
  const keychain = storage[keys_key]
  if (!record(keychain) || !allowed_topics.length) return {}

  const allowed = new Set(allowed_topics)
  const now = Math.floor(Date.now() / 1000)
  const sessions = []
  const topics = new Set<string>()
  const pairings = new Set<string>()
  const keys = new Set(['client_ed25519_seed'])
  for (const session of rows(storage[sessions_key])) {
    const { pairingTopic, self } = session
    if (
      !valid_session(session) ||
      !profile.accepts(session.namespaces) ||
      !allowed.has(session.topic) ||
      session.expiry <= now
    )
      continue
    const { topic } = session
    const key = keychain[topic]
    if (typeof key !== 'string' || !/^[0-9a-f]{64}$/i.test(key)) continue

    sessions.push(session)
    topics.add(topic)
    if (typeof pairingTopic === 'string') {
      pairings.add(pairingTopic)
      topics.add(pairingTopic)
    }
    if (record(self) && typeof self.publicKey === 'string')
      keys.add(self.publicKey)
  }
  if (!sessions.length) return {}

  return {
    [sessions_key]: sessions,
    [keys_key]: Object.fromEntries(
      Object.entries(keychain).filter(
        ([key, value]) =>
          typeof value === 'string' && (keys.has(key) || topics.has(key)),
      ),
    ),
    [pairings_key]: rows(storage[pairings_key]).filter(
      row => typeof row.topic === 'string' && pairings.has(row.topic),
    ),
    [subscriptions_key]: rows(storage[subscriptions_key]).filter(
      row => typeof row.topic === 'string' && topics.has(row.topic),
    ),
    [expirations_key]: rows(storage[expirations_key]).filter(
      row =>
        typeof row.target === 'string' &&
        row.target.startsWith('topic:') &&
        topics.has(row.target.slice('topic:'.length)),
    ),
  }
}

export class MemoryStorage implements IKeyValueStorage {
  private readonly profile: RelayProfile
  private readonly data: Map<string, unknown>

  constructor(
    profile: RelayProfile,
    snapshot: Record<string, unknown> = {},
    topics: string[] = [],
  ) {
    this.profile = profile
    this.data = new Map(
      Object.entries(connection_snapshot(snapshot, topics, profile)),
    )
  }

  checkpoint(topics: string[]) {
    return connection_snapshot(
      Object.fromEntries(this.data),
      topics,
      this.profile,
    )
  }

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
