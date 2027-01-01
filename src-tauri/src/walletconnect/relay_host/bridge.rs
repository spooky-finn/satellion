//! One pair of IPC channels. Only the isolated SDK receives storage; the wallet
//! receives a session summary and can claim the corresponding checkpoint once.
use super::evidence::{self, Approval, Proposal, Request};
use crate::eth::walletconnect::POLICY;
use serde_json::Value;
use std::{collections::HashMap, sync::Arc};
use tauri::ipc::Channel;
use walletconnect_core::{
    Storage, WalletConnectRequest,
    relay::{RelayCommand, RelayMessage, exceeds_limit},
    session_checkpoint,
};

use crate::walletconnect::now;

enum Link {
    Waiting,
    Connected {
        channel: Channel<RelayCommand>,
        initialized: bool,
    },
}

pub(super) struct RelayBridge {
    wallet: Channel<RelayMessage>,
    relay: Link,
    checkpoint: Option<(String, String, Storage)>,
    proposal: Option<Arc<Proposal>>,
    approving: Option<Approval>,
    requests: HashMap<(String, String), Request>,
}

impl RelayBridge {
    pub(super) fn new(wallet: Channel<RelayMessage>) -> Self {
        Self {
            wallet,
            relay: Link::Waiting,
            checkpoint: None,
            proposal: None,
            approving: None,
            requests: HashMap::new(),
        }
    }

    pub(super) fn listen(&mut self, channel: Channel<RelayCommand>) -> Result<(), String> {
        if !matches!(self.relay, Link::Waiting) {
            return Err("Already registered".into());
        }
        self.relay = Link::Connected {
            channel,
            initialized: false,
        };
        self.wallet
            .send(RelayMessage::Ready)
            .map_err(|e| e.to_string())
    }

    pub(super) fn proposal(
        &self,
        id: u64,
        args: &Value,
        address: String,
    ) -> Result<Approval, String> {
        let proposal = self
            .proposal
            .clone()
            .ok_or("WalletConnect requires a verified HTTPS proposal")?;
        Approval::new(proposal, id, args, address)
    }

    pub(super) fn take_request(&mut self, request: &WalletConnectRequest) -> Result<u32, String> {
        let key = (request.topic.clone(), request.id.clone());
        self.requests
            .remove(&key)
            .filter(|evidence| evidence.matches(request))
            .and_then(|event| u32::try_from(event.expiry).ok())
            .ok_or_else(|| "No matching verified WalletConnect request".into())
    }

    pub(super) async fn send(
        &mut self,
        command: RelayCommand,
        consent: Option<Approval>,
        dispatch: impl AsyncFnOnce(RelayCommand, &Channel<RelayCommand>) -> Result<(), String>,
    ) -> Result<(), String> {
        let Link::Connected {
            channel,
            initialized,
        } = &mut self.relay
        else {
            return Err("Inactive WalletConnect host".into());
        };
        let init = matches!(command, RelayCommand::Init { .. });
        if init && *initialized {
            return Err("WalletConnect host already initialized".into());
        }
        if !init && !*initialized {
            return Err("WalletConnect host is not initialized".into());
        }
        if let RelayCommand::Approve { id, args } = &command {
            let approved = consent
                .as_ref()
                .ok_or("Missing native WalletConnect consent")?;
            if self.approving.is_some()
                || *id != approved.command_id
                || args["id"] != approved.proposal.id
                || !self
                    .proposal
                    .as_ref()
                    .is_some_and(|p| Arc::ptr_eq(p, &approved.proposal))
            {
                return Err("WalletConnect proposal changed".into());
            }
            self.proposal = None;
        } else if let RelayCommand::Reject { args, .. } = &command {
            self.proposal.take_if(|p| args["id"] == p.id);
        }
        dispatch(command, channel).await?;
        if consent.is_some() {
            self.approving = consent;
        }
        if init {
            *initialized = true;
        }
        Ok(())
    }

    pub(super) fn take_checkpoint(&mut self, topic: &str) -> Result<(String, Storage), String> {
        self.checkpoint
            .take_if(|(approved, _, _)| approved == topic)
            .map(|(_, origin, storage)| (origin, storage))
            .ok_or_else(|| "The WalletConnect session has no saved relay keys".into())
    }

    /// False asks the SDK to send only the identifiers of an oversized request.
    pub(super) fn forward(&mut self, mut message: RelayMessage) -> Result<bool, String> {
        if matches!(message, RelayMessage::Ready) {
            return Err("Unexpected handshake".into());
        }
        if !matches!(
            self.relay,
            Link::Connected {
                initialized: true,
                ..
            }
        ) {
            return Err("WalletConnect host is not initialized".into());
        }
        match &message {
            RelayMessage::Diagnostic { stage } => {
                tracing::info!(?stage, "WalletConnect relay stage");
                return Ok(true);
            }
            RelayMessage::Request { .. } => {
                tracing::info!("WalletConnect request reached native IPC")
            }
            RelayMessage::InvalidRequest { .. } => {
                tracing::info!("WalletConnect request failed validation or IPC encoding")
            }
            _ => {}
        }
        if exceeds_limit(&message)? {
            if matches!(message, RelayMessage::Request { .. }) {
                return Ok(false);
            }
            return Err("WalletConnect message exceeds size limit".into());
        }
        let checkpoint = match &mut message {
            RelayMessage::Proposal { event } => {
                self.proposal = event["id"]
                    .as_u64()
                    .zip(evidence::origin(event))
                    .map(|(id, origin)| Arc::new(Proposal { id, origin }));
                None
            }
            RelayMessage::ProposalExpired { id } => {
                self.proposal.take_if(|p| p.id == *id);
                self.approving.take_if(|a| a.proposal.id == *id);
                None
            }
            RelayMessage::Error { id } => {
                self.approving.take_if(|a| a.command_id == *id);
                None
            }
            RelayMessage::Request { event, expiry } => {
                let Some((topic, id)) = event["topic"].as_str().zip(event["id"].as_u64()) else {
                    return Ok(false);
                };
                let key = (topic.to_owned(), id.to_string());
                self.requests.retain(|_, r| r.expiry > u64::from(now()));
                self.requests.remove(&key);
                if self.requests.len() >= 16 || evidence::origin(event).is_none() {
                    return Ok(false);
                }
                self.requests.insert(
                    key,
                    Request {
                        event: event.clone(),
                        expiry: *expiry,
                    },
                );
                None
            }
            RelayMessage::InvalidRequest { topic, id, .. } => {
                self.requests.remove(&(topic.clone(), id.to_string()));
                None
            }
            RelayMessage::Approved {
                id,
                session,
                storage,
            } => {
                let approval = self
                    .approving
                    .take_if(|a| a.command_id == *id)
                    .ok_or("Missing verified proposal")?;
                Some(Self::extract_checkpoint(session, storage, approval)?)
            }
            RelayMessage::SessionEnded { topic } => {
                self.requests.retain(|(t, _), _| t != topic);
                self.checkpoint
                    .take_if(|(approved, _, _)| approved == topic);
                None
            }
            _ => None,
        };
        self.wallet.send(message).map_err(|e| e.to_string())?;
        // Do not retain new keys if the wallet never received the approval.
        if let Some(checkpoint) = checkpoint {
            self.checkpoint = Some(checkpoint);
        }
        Ok(true)
    }

    fn extract_checkpoint(
        session: &Value,
        storage: &mut Storage,
        approval: Approval,
    ) -> Result<(String, String, Storage), String> {
        let topic = session
            .get("topic")
            .and_then(Value::as_str)
            .ok_or("Missing WalletConnect topic")?;
        let (saved, _) = session_checkpoint(storage, topic, now())
            .ok_or("Missing WalletConnect session checkpoint")?;
        if !(POLICY.matches_namespace)(
            &saved["namespaces"],
            &approval.address,
            &approval.permissions,
        ) {
            return Err("WalletConnect permissions changed after approval".into());
        }
        // Serde skips storage when sizing the wallet-facing message.
        if exceeds_limit(storage)? {
            return Err("WalletConnect checkpoint exceeds size limit".into());
        }
        Ok((
            topic.to_owned(),
            approval.proposal.origin.clone(),
            std::mem::take(storage),
        ))
    }
}
