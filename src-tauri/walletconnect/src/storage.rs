use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Policy, WalletConnectGrant};

pub type Storage = BTreeMap<String, Value>;

// Core and SignClient 2.25 storage keys. Keep in sync with sdk-storage.ts.
const SDK_SESSIONS: &str = "wc@2:client:0.3//session";
const SDK_KEYCHAIN: &str = "wc@2:core:0.3//keychain";
const SDK_PAIRINGS: &str = "wc@2:core:0.3//pairing";
const SDK_SUBSCRIPTIONS: &str = "wc@2:core:0.3//subscription";
const SDK_EXPIRATIONS: &str = "wc@2:core:0.3//expirer";

/// A WalletKit checkpoint paired with the wallet's approved grants. The entire
/// record is stored inside the encrypted wallet file.
#[derive(Clone, Default, Deserialize, Serialize)]
pub struct SavedConnections {
    grants: Vec<WalletConnectGrant>,
    storage: Storage,
}

pub fn session_checkpoint<'a>(
    storage: &'a Storage,
    topic: &str,
    now: u32,
) -> Option<(&'a Value, u32)> {
    let key = storage.get(SDK_KEYCHAIN)?[topic].as_str()?;
    if key.len() != 64 || !key.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let rows = storage.get(SDK_SESSIONS)?.as_array()?;
    let mut matching = rows
        .iter()
        .filter(|row| row["topic"].as_str() == Some(topic));
    let row = matching.next()?;
    let expiry = u32::try_from(row["expiry"].as_u64()?).ok()?;
    (matching.next().is_none() && expiry > now).then_some((row, expiry))
}

impl Policy {
    /// An SDK extension cannot extend the original permission. A checkpoint
    /// with different permissions requires pairing again, not narrowing.
    pub fn live_grant(
        &self,
        storage: &Storage,
        mut grant: WalletConnectGrant,
        now: u32,
    ) -> Option<WalletConnectGrant> {
        let (session, expiry) = session_checkpoint(storage, &grant.topic, now)?;
        let permissions = grant.permissions(self).ok()?;
        if !(self.matches_namespace)(&session["namespaces"], &grant.address, permissions) {
            return None;
        }
        grant.expires_at = grant.expires_at.min(expiry);
        (grant.expires_at > now).then_some(grant)
    }
}

impl SavedConnections {
    pub fn new(grants: Vec<WalletConnectGrant>, storage: Storage) -> Self {
        Self { grants, storage }
    }

    /// Settings IPC only needs grants, not a clone of the SDK keychain.
    pub fn active_grants(
        &self,
        policy: &Policy,
        now: u32,
    ) -> impl Iterator<Item = WalletConnectGrant> {
        self.grants
            .iter()
            .cloned()
            .filter_map(move |grant| policy.live_grant(&self.storage, grant, now))
    }

    pub(crate) fn storage_for(&self, topics: &[String]) -> Storage {
        let mut storage = self.storage.clone();
        retain_storage(&mut storage, topics);
        storage
    }

    pub fn prune(&mut self, policy: &Policy, now: u32) {
        self.grants = self.active_grants(policy, now).collect();
        let topics: Vec<_> = self
            .grants
            .iter()
            .map(|grant| grant.topic.clone())
            .collect();
        retain_storage(&mut self.storage, &topics);
    }

    pub fn topics(&self) -> impl Iterator<Item = &str> {
        self.grants.iter().map(|grant| grant.topic.as_str())
    }

    pub fn is_empty(&self) -> bool {
        self.grants.is_empty()
    }

    pub fn disconnect(&mut self, topic: &str) -> bool {
        let count = self.grants.len();
        self.grants.retain(|grant| grant.topic != topic);
        self.grants.len() != count
    }
}

/// Rebuild the allowlist from the remaining sessions rather than deleting keys
/// by topic: sessions may share a pairing, and a newer checkpoint can still
/// contain records for a session disconnected while the SDK was offline.
fn retain_storage(storage: &mut Storage, topics: &[String]) {
    if topics.is_empty() {
        storage.clear();
        return;
    }
    let mut active: BTreeSet<_> = topics.iter().cloned().collect();
    let mut keys = BTreeSet::from(["client_ed25519_seed".to_owned()]);
    let mut pairings = BTreeSet::new();
    if let Some(sessions) = storage.get_mut(SDK_SESSIONS).and_then(Value::as_array_mut) {
        sessions.retain(|row| {
            row["topic"]
                .as_str()
                .is_some_and(|topic| active.contains(topic))
        });
        for session in sessions {
            if let Some(pairing) = session["pairingTopic"].as_str() {
                pairings.insert(pairing.to_owned());
            }
            if let Some(key) = session["self"]["publicKey"].as_str() {
                keys.insert(key.to_owned());
            }
        }
    }
    active.extend(pairings.iter().cloned());
    storage.retain(|name, value| {
        match name.as_str() {
            SDK_SESSIONS => return value.is_array(),
            SDK_KEYCHAIN => {
                let Some(values) = value.as_object_mut() else {
                    return false;
                };
                values.retain(|key, _| keys.contains(key) || active.contains(key));
            }
            SDK_PAIRINGS | SDK_SUBSCRIPTIONS | SDK_EXPIRATIONS => {
                let Some(rows) = value.as_array_mut() else {
                    return false;
                };
                rows.retain(|row| match name.as_str() {
                    SDK_PAIRINGS => row["topic"].as_str().is_some_and(|t| pairings.contains(t)),
                    SDK_SUBSCRIPTIONS => row["topic"].as_str().is_some_and(|t| active.contains(t)),
                    _ => row["target"]
                        .as_str()
                        .and_then(|t| t.strip_prefix("topic:"))
                        .is_some_and(|t| active.contains(t)),
                });
            }
            _ => return false,
        }
        true
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn restore_keeps_shared_pairing_but_removes_ungranted_sessions_and_keys() {
        let mut storage = Storage::from([
            (
                SDK_SESSIONS.into(),
                json!([
                    {"topic": "live", "pairingTopic": "pair", "self": {"publicKey": "own"}},
                    {"topic": "old", "pairingTopic": "pair", "self": {"publicKey": "other"}}
                ]),
            ),
            (
                SDK_KEYCHAIN.into(),
                json!({"live":"a", "old":"b", "pair":"c", "own":"d", "other":"e"}),
            ),
            (
                "wc@2:core:0.3//subscription".into(),
                json!([{"topic":"old"}, {"topic":"pair"}]),
            ),
            (
                "wc@2:core:0.3//expirer".into(),
                json!([{"target":"topic:live"}, {"target":"topic:old"}]),
            ),
            ("history".into(), json!(["not session state"])),
        ]);
        retain_storage(&mut storage, &["live".into()]);
        assert_eq!(storage[SDK_SESSIONS].as_array().unwrap().len(), 1);
        assert_eq!(
            storage[SDK_KEYCHAIN],
            json!({"live":"a", "pair":"c", "own":"d"})
        );
        assert_eq!(
            storage["wc@2:core:0.3//subscription"],
            json!([{"topic":"pair"}])
        );
        assert_eq!(
            storage["wc@2:core:0.3//expirer"],
            json!([{"target":"topic:live"}])
        );
        assert!(!storage.contains_key("history"));
        retain_storage(&mut storage, &[]);
        assert!(storage.is_empty());
    }
}
