//! One pair of IPC channels. Only the isolated SDK receives storage; the wallet
//! receives a session summary and can claim the corresponding checkpoint once.
use serde_json::Value;
use tauri::ipc::Channel;
use walletconnect_core::{
    Storage,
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
    checkpoint: Option<(String, Storage)>,
}

impl RelayBridge {
    pub(super) fn new(wallet: Channel<RelayMessage>) -> Self {
        Self {
            wallet,
            relay: Link::Waiting,
            checkpoint: None,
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

    pub(super) async fn send(
        &mut self,
        command: RelayCommand,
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
        dispatch(command, channel).await?;
        if init {
            *initialized = true;
        }
        Ok(())
    }

    pub(super) fn take_checkpoint(&mut self, topic: &str) -> Result<Storage, String> {
        self.checkpoint
            .take_if(|(approved, _)| approved == topic)
            .map(|(_, storage)| storage)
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
            RelayMessage::Approved {
                session, storage, ..
            } => Some(Self::extract_checkpoint(session, storage)?),
            RelayMessage::SessionEnded { topic } => {
                self.checkpoint.take_if(|(approved, _)| approved == topic);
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
    ) -> Result<(String, Storage), String> {
        let topic = session
            .get("topic")
            .and_then(Value::as_str)
            .ok_or("Missing WalletConnect topic")?;
        if session_checkpoint(storage, topic, now()).is_none() {
            return Err("Missing WalletConnect session checkpoint".into());
        }
        // Serde skips storage when sizing the wallet-facing message.
        if exceeds_limit(storage)? {
            return Err("WalletConnect checkpoint exceeds size limit".into());
        }
        Ok((topic.to_owned(), std::mem::take(storage)))
    }
}
