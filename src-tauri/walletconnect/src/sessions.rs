use std::collections::HashMap;

use crate::{
    Claim, Policy, Preparation, SavedConnections, Storage, WalletConnectGrant,
    WalletConnectRequest,
    grant::{Grant, OUTSIDE_SESSION},
    request::PendingRequest,
};

const MAX_GRANTS: usize = 16;

/// Grants are per topic, but only one request may be under review per wallet.
pub struct Sessions<Account, Prepared, Receipt> {
    policy: &'static Policy,
    grants: HashMap<String, Grant<Account, Receipt>>,
    pending: Option<PendingRequest<Account, Prepared>>,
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
        let active = Grant::new(&grant, self.policy, address)?;
        self.grants.insert(grant.topic, active);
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
        self.pending.take_if(|pending| pending.topic() == topic);
    }

    fn prune_expired(&mut self, now: u32) {
        self.grants.retain(|_, grant| grant.active(now));
        self.pending.take_if(|pending| pending.expired(now));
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
        let preparation = grant.reserve(request, address, now)?;
        self.pending = Some(PendingRequest::new(&preparation, request.chain));
        Ok(preparation)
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
            .filter(|pending| pending.preparing(preparation))
            .ok_or("WalletConnect request was cancelled during preparation")?;
        match result {
            Ok(prepared) => Ok(pending.ready(prepared, review)),
            Err(error) => {
                self.pending = None;
                Err(error)
            }
        }
    }

    pub fn reject(&mut self, handle: &str) {
        self.pending.take_if(|pending| pending.has_handle(handle));
    }

    pub fn claim_approval(
        &mut self,
        handle: &str,
        now: u32,
    ) -> Result<Option<Claim<Account, Prepared>>, String> {
        let pending = self
            .pending
            .as_mut()
            .ok_or("No matching WalletConnect request to approve")?;
        let claim = pending.claim(handle, now)?;
        if claim.is_none() {
            self.pending = None;
        }
        Ok(claim)
    }

    /// Consumes confirmation once while keeping the request cancellable during execution.
    pub fn consume_confirmation(&mut self, approval: &Claim<Account, Prepared>) -> bool {
        self.pending
            .as_mut()
            .is_some_and(|pending| pending.consume_confirmation(approval))
    }

    pub fn finish_approval(
        &mut self,
        approval: &Claim<Account, Prepared>,
        receipt: Option<Receipt>,
    ) {
        // A late completion must neither release a newer review nor attach its receipt.
        if let Some(pending) = self.pending.take_if(|pending| pending.matches(approval))
            && let Some(grant) = self.grants.get_mut(pending.topic())
        {
            grant.record_receipt(pending.id(), receipt);
        }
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
            .ok_or(OUTSIDE_SESSION)?
            .publication(id, handle, address, now)
    }
}
