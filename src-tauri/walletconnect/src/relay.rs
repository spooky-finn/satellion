//! Wire contract for the main and isolated WebViews. Serde direction matters:
//! the wallet must neither inject nor read the SDK keychain.
use crate::Storage;
use serde::{Deserialize, Serialize};
use serde_json::Value;

const MAX_MESSAGE_BYTES: usize = 512 * 1024;

pub fn exceeds_limit(value: &impl Serialize) -> Result<bool, String> {
    let bytes = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    Ok(bytes.len() > MAX_MESSAGE_BYTES)
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum RelayCommand {
    Init {
        id: u64,
        project: String,
        #[serde(default, skip_deserializing)]
        storage: Storage,
        #[serde(default, skip_deserializing)]
        topics: Vec<String>,
    },
    Pair {
        id: u64,
        args: Value,
    },
    Approve {
        id: u64,
        args: Value,
    },
    Reject {
        id: u64,
        args: Value,
    },
    Respond {
        id: u64,
        args: Value,
        fingerprint: Option<String>,
        #[serde(skip_serializing)]
        handle: Option<String>,
    },
    Emit {
        id: u64,
        args: Value,
    },
    Disconnect {
        id: u64,
        topic: String,
    },
    Notify {
        id: u64,
    },
}

pub struct Publication {
    pub topic: String,
    pub id: String,
    pub handle: String,
}

impl RelayCommand {
    /// Plain protocol errors need no grant. Results and error data (which may
    /// contain a transaction hash) must be tied to a live native request.
    pub fn publication(&self) -> Result<Option<Publication>, String> {
        let Self::Respond { args, handle, .. } = self else {
            return Ok(None);
        };
        let response = args
            .get("response")
            .and_then(Value::as_object)
            .ok_or("Invalid WalletConnect response")?;
        if !response.contains_key("result")
            && response.get("error").and_then(|e| e.get("data")).is_none()
        {
            return Ok(None);
        }
        let topic = args
            .get("topic")
            .and_then(Value::as_str)
            .ok_or("Missing response topic")?
            .to_owned();
        let id = response
            .get("id")
            .and_then(Value::as_u64)
            .ok_or("Missing response ID")?
            .to_string();
        let handle = handle
            .clone()
            .ok_or("Missing WalletConnect request handle")?;
        Ok(Some(Publication { topic, id, handle }))
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RelayStage {
    RelayMessage,
    VerifyStarted,
    VerifyFinished,
    SdkRequest,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum RelayMessage {
    Ready,
    Diagnostic {
        stage: RelayStage,
    },
    Ok {
        id: u64,
    },
    Started {
        id: u64,
        sessions: Vec<Value>,
    },
    Approved {
        id: u64,
        session: Value,
        #[serde(default, skip_serializing)]
        storage: Storage,
    },
    Error {
        id: u64,
    },
    ChangedRequest {
        id: u64,
    },
    Proposal {
        event: Value,
    },
    Request {
        event: Value,
        expiry: u64,
    },
    InvalidRequest {
        topic: String,
        id: u64,
        expiry: u64,
    },
    SessionEnded {
        topic: String,
    },
    ProposalExpired {
        id: u64,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_plain_errors_can_be_sent_without_a_request_handle() {
        let publication = |response| {
            RelayCommand::Respond {
                id: 1,
                args: json!({"topic": "app", "response": response}),
                fingerprint: None,
                handle: None,
            }
            .publication()
        };
        assert!(
            publication(json!({"id": 7, "error": {"code": 4001}}))
                .unwrap()
                .is_none()
        );
        assert!(publication(json!({"id": 7, "error": {"data": "hash"}})).is_err());
        assert!(publication(json!({"id": 7, "result": null})).is_err());
    }

    #[test]
    fn wallet_ipc_cannot_supply_or_receive_sdk_storage() {
        for field in ["storage", "topics"] {
            let mut init = json!({"type": "init", "id": 1, "project": "fixture"});
            init[field] = if field == "storage" {
                json!({})
            } else {
                json!([])
            };
            assert!(serde_json::from_value::<RelayCommand>(init).is_err());
        }

        let approval: RelayMessage = serde_json::from_value(json!({
            "type": "approved", "id": 2, "session": {"topic": "approved"},
            "storage": {"keychain": "relay only"}
        }))
        .unwrap();
        assert_eq!(
            serde_json::to_value(approval).unwrap(),
            json!({"type": "approved", "id": 2, "session": {"topic": "approved"}})
        );
    }
}
