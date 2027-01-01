//! The main WebView can ask for a review, but it cannot attest its own origin.
//! Keep the evidence from the isolated WalletKit channel until the matching IPC.
use crate::eth::walletconnect::POLICY;
use serde_json::Value;
use walletconnect_core::{WalletConnectChainGrant, WalletConnectRequest, normalized_origin};

pub(super) fn origin(event: &Value) -> Option<String> {
    let verified = &event["verifyContext"]["verified"];
    if verified["validation"] != "VALID" || verified.get("isScam").is_some_and(|flag| flag != false)
    {
        return None;
    }
    normalized_origin(verified["origin"].as_str()?)
}

pub(super) struct Proposal {
    pub id: u64,
    pub origin: String,
}

pub(super) struct Approval {
    pub proposal: std::sync::Arc<Proposal>,
    pub command_id: u64,
    pub address: String,
    pub permissions: WalletConnectChainGrant,
}

impl Approval {
    pub fn new(
        proposal: std::sync::Arc<Proposal>,
        command_id: u64,
        args: &Value,
        address: String,
    ) -> Result<Self, String> {
        let namespaces = &args["namespaces"];
        let error = "Invalid WalletConnect approval scope";
        let scope = namespaces
            .as_object()
            .and_then(|ns| ns.values().next())
            .ok_or(error)?;
        let permissions = WalletConnectChainGrant {
            id: POLICY.chain_id,
            methods: serde_json::from_value(scope["methods"].clone()).map_err(|_| error)?,
            events: serde_json::from_value(scope["events"].clone()).map_err(|_| error)?,
        };
        if args["id"] != proposal.id
            || !permissions
                .methods
                .iter()
                .all(|v| POLICY.methods.contains(&v.as_str()))
            || !permissions
                .events
                .iter()
                .all(|v| POLICY.events.contains(&v.as_str()))
            || !(POLICY.matches_namespace)(namespaces, &address, &permissions)
        {
            return Err(error.into());
        }
        Ok(Self {
            proposal,
            command_id,
            address,
            permissions,
        })
    }

    pub fn description(&self) -> String {
        format!(
            "Verified HTTPS origin: {}\nEthereum mainnet account: {}\nMethods: {}\nEvents: {}\nAllow this dApp to see your account and send requests? Each signature requires separate approval.",
            self.proposal.origin,
            self.address,
            self.permissions.methods.join(", "),
            self.permissions.events.join(", ")
        )
    }
}

pub(super) struct Request {
    pub event: Value,
    pub expiry: u64,
}

impl Request {
    pub fn matches(&self, request: &WalletConnectRequest) -> bool {
        let params = &self.event["params"];
        let call = &params["request"];
        let Some(origin) = origin(&self.event) else {
            return false;
        };
        let Ok(wallet_params) = serde_json::from_str::<Value>(&request.params_json) else {
            return false;
        };
        self.event["topic"] == request.topic
            && self.event["id"]
                .as_u64()
                .is_some_and(|id| id.to_string() == request.id)
            && request.verified_origin.as_ref() == Some(&origin)
            && params["chainId"] == format!("eip155:{}", request.chain)
            && call["method"] == request.method
            && u64::from(request.expires_at) <= self.expiry
            && decode(&call["params"], 0) == Some(wallet_params)
    }
}

// Mirror the collision-free container tags from relay-wire.ts. Typed integers
// cross the wallet IPC as decimal strings. Never unwrap an arbitrary object.
fn decode(v: &Value, depth: usize) -> Option<Value> {
    if depth > 64 || v.is_object() {
        return None;
    }
    let Some(parts) = v.as_array() else {
        return Some(v.clone());
    };
    let [tag, data] = parts.as_slice() else {
        return None;
    };
    match tag.as_str()? {
        "bigint" if data.is_string() => Some(data.clone()),
        "array" => data
            .as_array()?
            .iter()
            .map(|v| decode(v, depth + 1))
            .collect::<Option<Vec<_>>>()
            .map(Value::Array),
        "object" => {
            let mut result = serde_json::Map::new();
            for entry in data.as_array()? {
                let [key, value] = entry.as_array()?.as_slice() else {
                    return None;
                };
                if result
                    .insert(key.as_str()?.into(), decode(value, depth + 1)?)
                    .is_some()
                {
                    return None;
                }
            }
            Some(Value::Object(result))
        }
        _ => None,
    }
}
