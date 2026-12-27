use std::collections::HashMap;

use tokio_util::sync::CancellationToken;

use crate::{Peer, Policy, SavedConnections, Storage, WalletConnectGrant, WalletConnectRequest};

const MAX_GRANTS: usize = 16;
const MAX_REQUESTS_PER_GRANT: usize = 128;

/// One request may be under review per wallet. The account, prepared action
/// and publication receipt belong to the integration, not the relay.
pub struct Sessions<Account, Prepared, Receipt> {
    policy: &'static Policy,
    grants: HashMap<String, Grant<Account, Receipt>>,
    pending: Option<PendingRequest<Account, Prepared>>,
}

struct GrantedRequest<Receipt> {
    handle: String,
    expires_at: u32,
    receipt: Option<Receipt>,
}

struct Grant<Account, Receipt> {
    expires_at: u32,
    address: Account,
    peer: Peer,
    methods: Vec<String>,
    requests: HashMap<String, GrantedRequest<Receipt>>,
    cancelled: CancellationToken,
}

impl<A, R> Drop for Grant<A, R> {
    fn drop(&mut self) {
        self.cancelled.cancel();
    }
}

/// Distinguishes requests even when a dApp reuses a JSON-RPC ID after expiry.
#[derive(Clone, PartialEq, Eq)]
struct RequestKey {
    id: String,
    topic: String,
    handle: String,
    instance: u128,
}

struct PendingRequest<Account, Prepared> {
    key: RequestKey,
    address: Account,
    peer: Peer,
    chain: u32,
    expires_at: u32,
    cancelled: CancellationToken,
    phase: RequestPhase<Prepared>,
}

enum RequestPhase<Prepared> {
    Preparing,
    Ready(Box<Prepared>),
    Confirming,
    Executing,
}

pub struct Preparation<Account> {
    key: RequestKey,
    pub peer: Peer,
    pub expires_at: u32,
    pub address: Account,
    pub cancelled: CancellationToken,
}

pub struct Claim<Account, Prepared> {
    key: RequestKey,
    pub address: Account,
    pub peer: Peer,
    pub chain: u32,
    pub expires_at: u32,
    pub prepared: Prepared,
    pub cancelled: CancellationToken,
}

impl<Account: Copy + Eq + std::str::FromStr, Prepared, Receipt: Copy>
    Sessions<Account, Prepared, Receipt>
{
    pub fn new(policy: &'static Policy) -> Self {
        Self {
            policy,
            grants: HashMap::new(),
            pending: None,
        }
    }

    pub fn authorize(
        &mut self,
        grant: WalletConnectGrant,
        address: Account,
        now: u32,
    ) -> Result<(), String> {
        if grant.address.parse::<Account>().ok() != Some(address) {
            return Err("The active wallet account changed".into());
        }
        self.prune_expired(now);
        if grant.expires_at <= now {
            return Err("The WalletConnect session expired".into());
        }
        if self.grants.len() >= MAX_GRANTS || self.grants.contains_key(&grant.topic) {
            return Err("Disconnect a WalletConnect session before connecting another".into());
        }
        let methods = grant.permissions(self.policy)?.methods.clone();
        let peer = Peer::from_grant(&grant)?;
        self.grants.insert(
            grant.topic,
            Grant {
                expires_at: grant.expires_at,
                address,
                peer,
                methods,
                requests: HashMap::new(),
                cancelled: CancellationToken::new(),
            },
        );
        Ok(())
    }

    /// The SDK gets keys only for sessions authorized here, under the same
    /// policy, active account and timestamp as the checkpoint validation.
    pub fn restore(
        &mut self,
        saved: &SavedConnections,
        address: Account,
        now: u32,
    ) -> (Vec<String>, Storage) {
        let mut topics = Vec::new();
        for grant in saved.active_grants(self.policy, now) {
            let topic = grant.topic.clone();
            if self.authorize(grant, address, now).is_ok() {
                topics.push(topic);
            }
        }
        let storage = saved.storage_for(&topics);
        (topics, storage)
    }

    pub fn disconnect(&mut self, topic: &str) {
        self.grants.remove(topic);
        self.pending.take_if(|pending| pending.key.topic == topic);
    }

    fn prune_expired(&mut self, now: u32) {
        self.grants.retain(|_, grant| grant.expires_at > now);
        self.cancel_pending_if(|pending| pending.expires_at <= now);
    }

    pub fn begin_request(
        &mut self,
        request: &WalletConnectRequest,
        address: Account,
        now: u32,
    ) -> Result<Preparation<Account>, String> {
        request.validate(now)?;
        self.prune_expired(now);
        if self.pending.is_some() {
            return Err("Another WalletConnect request is awaiting review".into());
        }
        let grant = self
            .grants
            .get_mut(&request.topic)
            .ok_or("WalletConnect session is disconnected")?;
        if grant.address != address
            || request.chain != self.policy.chain_id
            || !grant.methods.contains(&request.method)
        {
            return Err("This account, network or method is outside the approved session".into());
        }
        let expires_at = request.expires_at.min(grant.expires_at);
        if expires_at <= now {
            return Err("The WalletConnect request expired".into());
        }
        let peer = grant.peer.for_request(request.verified_origin.as_deref())?;

        grant.requests.retain(|_, request| request.expires_at > now);
        if grant.requests.len() >= MAX_REQUESTS_PER_GRANT
            || grant.requests.contains_key(&request.id)
        {
            return Err("Duplicate request or session request limit reached".into());
        }
        grant.requests.insert(
            request.id.clone(),
            GrantedRequest {
                handle: request.handle.clone(),
                expires_at,
                receipt: None,
            },
        );
        let key = RequestKey {
            id: request.id.clone(),
            topic: request.topic.clone(),
            handle: request.handle.clone(),
            instance: rand::random(),
        };
        let cancelled = grant.cancelled.child_token();
        self.pending = Some(PendingRequest {
            key: key.clone(),
            address,
            peer: peer.clone(),
            chain: request.chain,
            expires_at,
            cancelled: cancelled.clone(),
            phase: RequestPhase::Preparing,
        });
        Ok(Preparation {
            key,
            peer,
            expires_at,
            address,
            cancelled,
        })
    }

    /// Return only the review derived from the action retained for approval.
    pub fn finish_request<Review>(
        &mut self,
        preparation: &Preparation<Account>,
        result: Result<Prepared, String>,
        review: impl FnOnce(&Prepared) -> Review,
    ) -> Result<Review, String> {
        let pending = self
            .pending
            .as_mut()
            .filter(|pending| {
                pending.key == preparation.key && matches!(pending.phase, RequestPhase::Preparing)
            })
            .ok_or("WalletConnect request was cancelled during preparation")?;
        match result {
            Ok(prepared) => {
                let preview = review(&prepared);
                pending.phase = RequestPhase::Ready(Box::new(prepared));
                Ok(preview)
            }
            Err(error) => {
                pending.cancelled.cancel();
                self.pending = None;
                Err(error)
            }
        }
    }

    pub fn reject(&mut self, handle: &str) {
        self.cancel_pending_if(|pending| pending.key.handle == handle);
    }

    fn cancel_pending_if(
        &mut self,
        matches: impl FnOnce(&PendingRequest<Account, Prepared>) -> bool,
    ) {
        if let Some(pending) = self.pending.take_if(|pending| matches(pending)) {
            pending.cancelled.cancel();
        }
    }

    pub fn claim_approval(
        &mut self,
        handle: &str,
        now: u32,
    ) -> Result<Option<Claim<Account, Prepared>>, String> {
        let pending = self
            .pending
            .as_mut()
            .filter(|pending| {
                pending.key.handle == handle
                    && matches!(
                        pending.phase,
                        RequestPhase::Preparing | RequestPhase::Ready(_)
                    )
            })
            .ok_or("No matching WalletConnect request to approve")?;
        if pending.expires_at <= now {
            self.reject(handle);
            return Ok(None);
        }
        if pending.cancelled.is_cancelled() {
            return Err("WalletConnect request disconnected".into());
        }
        let prepared = match std::mem::replace(&mut pending.phase, RequestPhase::Confirming) {
            RequestPhase::Ready(prepared) => *prepared,
            previous => {
                pending.phase = previous;
                return Err("The WalletConnect request is still being prepared".into());
            }
        };
        Ok(Some(Claim {
            key: pending.key.clone(),
            address: pending.address,
            peer: pending.peer.clone(),
            chain: pending.chain,
            expires_at: pending.expires_at,
            prepared,
            cancelled: pending.cancelled.clone(),
        }))
    }

    /// Consumes confirmation once while keeping the request cancellable during execution.
    pub fn consume_confirmation(&mut self, approval: &Claim<Account, Prepared>) -> bool {
        if let Some(pending) = self.pending.as_mut().filter(|pending| {
            pending.key == approval.key && matches!(pending.phase, RequestPhase::Confirming)
        }) {
            pending.phase = RequestPhase::Executing;
            true
        } else {
            false
        }
    }

    pub fn finish_approval(
        &mut self,
        approval: &Claim<Account, Prepared>,
        receipt: Option<Receipt>,
    ) {
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| pending.key == approval.key)
            && let Some(entry) = self
                .grants
                .get_mut(&approval.key.topic)
                .and_then(|grant| grant.requests.get_mut(&approval.key.id))
        {
            entry.receipt = receipt;
        }
        self.cancel_pending_if(|pending| pending.key == approval.key);
    }

    pub fn publication(
        &self,
        topic: &str,
        id: &str,
        handle: &str,
        address: Account,
        now: u32,
    ) -> Result<Option<Receipt>, String> {
        self.grants
            .get(topic)
            .filter(|grant| {
                grant.expires_at > now
                    && grant.address == address
                    && !grant.cancelled.is_cancelled()
            })
            .and_then(|grant| grant.requests.get(id))
            .filter(|entry| entry.handle == handle && entry.expires_at > now)
            .map(|entry| entry.receipt)
            .ok_or_else(|| "WalletConnect request is outside the active wallet session".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const POLICY: Policy = Policy {
        chain_id: 1,
        methods: &["sign"],
        events: &[],
        matches_namespace: |_, _, _| true,
    };
    type State = Sessions<u32, &'static str, u64>;
    const ACCOUNT: u32 = 42;

    fn grant(topic: &str) -> WalletConnectGrant {
        serde_json::from_value(json!({
            "topic": topic, "address": ACCOUNT.to_string(),
            "origin": "https://swap.example", "sdk_verified_origin": "https://swap.example",
            "expires_at": 300, "chains": [{"id": 1, "methods": ["sign"], "events": []}]
        }))
        .unwrap()
    }

    fn connected(topic: &str) -> State {
        let mut sessions = State::new(&POLICY);
        sessions.authorize(grant(topic), ACCOUNT, 1).unwrap();
        sessions
    }

    #[test]
    fn walletconnect_grant_replacement_discards_stale_requests() {
        let topic = "1".repeat(64);
        let request: WalletConnectRequest = serde_json::from_value(json!({
            "topic": topic,
            "id": "2",
            "handle": "2".repeat(32),
            "chain": 1,
            "method": "sign",
            "params_json": "[]",
            "expires_at": 120,
        }))
        .unwrap();
        let mut state = connected(&topic);
        let original = state.begin_request(&request, ACCOUNT, 1).unwrap();
        let claim = |state: &mut State| state.claim_approval(&request.handle, 1);
        assert_eq!(
            claim(&mut state).err().as_deref(),
            Some("The WalletConnect request is still being prepared")
        );

        state.disconnect(&topic);
        assert!(original.cancelled.is_cancelled());
        state.authorize(grant(&topic), ACCOUNT, 1).unwrap();
        let replacement = state.begin_request(&request, ACCOUNT, 1).unwrap();
        assert!(
            state
                .finish_request(&original, Ok("reviewed"), |_| ())
                .is_err()
        );
        state
            .finish_request(&replacement, Ok("reviewed"), |_| ())
            .unwrap();
        let approval = claim(&mut state).unwrap().unwrap();
        assert!(claim(&mut state).is_err());
        assert!(state.consume_confirmation(&approval));
        assert!(!approval.cancelled.is_cancelled());
        assert!(!state.consume_confirmation(&approval));
        assert!(state.begin_request(&request, ACCOUNT, 1).is_err());
        state.reject(&request.handle);
        assert!(approval.cancelled.is_cancelled());
    }

    #[test]
    fn walletconnect_expired_approval_cannot_consume_reused_request_id() {
        let topic = "1".repeat(64);
        let request = |expires_at, handle: &str| {
            serde_json::from_value(json!({
                "topic": topic,
                "id": "2",
                "handle": handle,
                "chain": 1,
                "method": "sign",
                "params_json": "[]",
                "expires_at": expires_at,
            }))
            .unwrap()
        };
        let mut state = connected(&topic);
        let prepare = |state: &mut State, expires_at, now, handle| {
            let preparation = state
                .begin_request(&request(expires_at, handle), ACCOUNT, now)
                .unwrap();
            state
                .finish_request(&preparation, Ok("reviewed"), |_| ())
                .unwrap();
        };

        let old_handle = "1".repeat(32);
        let new_handle = "2".repeat(32);
        prepare(&mut state, 120, 1, &old_handle);
        let expired = state.claim_approval(&old_handle, 1).unwrap().unwrap();
        prepare(&mut state, 240, 120, &new_handle);
        assert!(expired.cancelled.is_cancelled());
        assert!(!state.consume_confirmation(&expired));
        state.finish_approval(&expired, None);
        state.reject(&old_handle);
        assert!(state.claim_approval(&old_handle, 120).is_err());
        let replacement = state.claim_approval(&new_handle, 120).unwrap().unwrap();
        assert!(!replacement.cancelled.is_cancelled());
        state.reject(&new_handle);
        assert!(replacement.cancelled.is_cancelled());
        assert!(!state.consume_confirmation(&replacement));
    }

    #[test]
    fn elapsed_request_deadline_cannot_start_preparation_under_a_live_grant() {
        let topic = "1".repeat(64);
        let mut state = connected(&topic);
        let request = serde_json::from_value(json!({
            "topic": topic, "id": "1", "handle": "1".repeat(32), "chain": 1,
            "method": "sign", "params_json": "[]", "expires_at": 9,
        }))
        .unwrap();
        assert!(state.begin_request(&request, ACCOUNT, 9).is_err());
    }

    #[test]
    fn request_verification_requires_matching_sdk_origins_and_normalizes_default_ports() {
        let topic = "1".repeat(64);
        let mut state = connected(&topic);
        let mut request: WalletConnectRequest = serde_json::from_value(json!({
            "topic": topic, "id": "1", "handle": "1".repeat(32), "chain": 1,
            "method": "sign", "params_json": "[]", "expires_at": 61,
            "verified_origin": "https://SWAP.example:443",
        }))
        .unwrap();
        let display = |state: &mut State, request: &WalletConnectRequest| {
            let preparation = state.begin_request(request, ACCOUNT, 1).unwrap();
            let prepared_origin = preparation.peer.sdk_reported_origin().map(str::to_owned);
            state
                .finish_request(&preparation, Ok("reviewed"), |_| ())
                .unwrap();
            let approval = state.claim_approval(&request.handle, 1).unwrap().unwrap();
            state.finish_approval(&approval, None);
            assert_eq!(
                prepared_origin.as_deref(),
                approval.peer.sdk_reported_origin()
            );
            approval.peer.display()
        };
        let peer = display(&mut state, &request);
        assert!(peer.contains("https://swap.example"));
        assert!(peer.contains("wallet UI reports WalletConnect Verify match"));
        request.id = "2".into();
        request.verified_origin = None;
        assert!(display(&mut state, &request).contains("unverified"));
        state.disconnect(&topic);
        let metadata_claim = serde_json::from_value(json!({
            "topic": topic, "address": ACCOUNT.to_string(), "origin": "https://swap.example", "verified": true,
            "expires_at": 121, "chains": [{"id": 1, "methods": ["sign"], "events": []}],
        })).unwrap();
        state.authorize(metadata_claim, ACCOUNT, 1).unwrap();
        request.verified_origin = Some("https://swap.example".into());
        assert!(display(&mut state, &request).contains("unverified"));
    }
}
