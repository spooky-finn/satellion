//! Bind the relay to the wallet generation and account/network that opened it.
use walletconnect_core::relay::RelayCommand;

use crate::{
    config::Config,
    eth::walletconnect::active_address,
    session::{SK, Session, SessionAccess},
    walletconnect::{WalletConnectConfig, now, persistence},
};

#[derive(Clone)]
pub(crate) struct RelayAccess {
    access: SessionAccess,
    scope: String,
}

impl RelayAccess {
    pub(crate) async fn capture(config: &Config, sk: &SK) -> Result<Self, String> {
        let mut keeper = sk.lock().await;
        let session = keeper.unexpired_session()?;
        Ok(Self {
            access: session.access().clone(),
            scope: persistence::scope(config, &session.wallet),
        })
    }

    pub(super) fn revoked(&self) -> bool {
        self.access.is_cancelled()
    }

    pub(super) async fn clear_grants(&self, sk: &SK) {
        let mut keeper = sk.lock().await;
        // Retrying an old teardown must not clear a replacement wallet's grants.
        if !self.revoked() {
            keeper.clear_walletconnect();
        }
    }

    /// Keep both the keeper and revocation locks through the synchronous handoff.
    pub(in crate::walletconnect) async fn with_session<T>(
        &self,
        config: &Config,
        sk: &SK,
        action: impl FnOnce(&mut Session, &str) -> Result<T, String>,
    ) -> Result<T, String> {
        sk.lock()
            .await
            .with_current_session(&self.access, |session| {
                if self.scope != persistence::scope(config, &session.wallet) {
                    return Err("WalletConnect account or network changed".into());
                }
                action(session, &self.scope)
            })
    }

    pub(crate) async fn dispatch(
        &self,
        command: RelayCommand,
        config: &Config,
        sk: &SK,
        send: impl FnOnce(RelayCommand) -> Result<(), String>,
    ) -> Result<(), String> {
        if let RelayCommand::Init { id, project, .. } = command {
            let settings = WalletConnectConfig::enabled(config)?;
            if project != settings.project_id() {
                return Err("WalletConnect project changed".into());
            }
            return self
                .with_session(config, sk, |session, scope| {
                    let (topics, storage) = persistence::restore(session, scope)?;
                    send(RelayCommand::Init {
                        id,
                        project,
                        storage,
                        topics,
                    })
                })
                .await;
        }

        if matches!(command, RelayCommand::Approve { .. }) {
            WalletConnectConfig::enabled(config)?;
            return self.with_session(config, sk, |_, _| send(command)).await;
        }
        let Some(publication) = command.publication()? else {
            return send(command);
        };
        WalletConnectConfig::enabled(config)?;
        self.with_session(config, sk, |session, _| {
            session.walletconnect.publication(
                &publication.topic,
                &publication.id,
                &publication.handle,
                active_address(session)?,
                now(),
            )?;
            send(command)
        })
        .await
    }
}
