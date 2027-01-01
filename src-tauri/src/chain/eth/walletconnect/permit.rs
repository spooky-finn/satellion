//! Typed data is an offline capability. The only supported schema narrows
//! authority to zero, even if a relayer submits it after disconnect.
use alloy::{
    primitives::{Address, B256, U256},
    sol,
    sol_types::SolStruct,
};
use alloy_dyn_abi::eip712::TypedData;
use serde_json::Value;

use super::{WalletConnectReview, now, policy::MAINNET_ID, typed_data};
use crate::eth::{constants::USDC, provider::checked_http_provider};

sol! {
    struct Permit {
        address owner;
        address spender;
        uint256 value;
        uint256 nonce;
        uint256 deadline;
    }

    #[sol(rpc)]
    interface PermitToken {
        function DOMAIN_SEPARATOR() external view returns (bytes32);
        function nonces(address owner) external view returns (uint256);
    }
}

pub(super) struct Revocation {
    pub(super) digest: B256,
    domain: B256,
    owner: Address,
    nonce: U256,
    deadline: u32,
}

impl Revocation {
    pub(super) fn review(
        payload: &Value,
        chain: u32,
        owner: Address,
        review: &mut WalletConnectReview,
    ) -> Result<Self, String> {
        let digest = typed_data::review_typed_data(payload, chain, review)?;
        let error = "Only exact, zero-value ERC-2612 revocations for mainnet USDC are supported";
        let typed: TypedData = match payload.as_str() {
            Some(text) => serde_json::from_str(text),
            None => serde_json::from_value(payload.clone()),
        }
        .map_err(|_| error)?;
        if chain != MAINNET_ID
            || typed.domain.verifying_contract != Some(USDC.address)
            || typed.encode_type().map_err(|_| error)? != Permit::eip712_encode_type()
        {
            return Err(error.into());
        }
        let integer = |name: &str| {
            let v = &typed.message[name];
            v.as_u64()
                .map(U256::from)
                .or_else(|| v.as_str()?.parse::<U256>().ok())
                .ok_or(error)
        };
        let spender = typed.message["spender"]
            .as_str()
            .and_then(|s| s.parse::<Address>().ok())
            .filter(|a| !a.is_zero())
            .ok_or(error)?;
        let nonce = integer("nonce")?;
        let deadline = u32::try_from(integer("deadline")?).map_err(|_| error)?;
        let expected = Permit {
            owner,
            spender,
            value: U256::ZERO,
            nonce,
            deadline: U256::from(deadline),
        };
        // Bind the policy to the digest itself, including signer, exact type,
        // domain, amount, nonce and deadline, independent of display coercions.
        if expected.eip712_signing_hash(&typed.domain) != digest {
            return Err(error.into());
        }
        let action = Self {
            digest,
            domain: typed.domain.separator(),
            owner,
            nonce,
            deadline,
        };
        action.check_time()?;
        review.title = "Sign USDC allowance revocation".into();
        review
            .fields
            .push(("New allowance".into(), "0 USDC".into()));
        review.warn("A signature alone does not revoke access. Confirm submission and the final on-chain allowance.");
        Ok(action)
    }

    pub(super) fn check_time(&self) -> Result<(), String> {
        if !(1..=300).contains(&self.deadline.saturating_sub(now())) {
            return Err("Revocation deadline must be within the next five minutes".into());
        }
        Ok(())
    }

    pub(super) async fn check_state(&self, url: &str) -> Result<(), String> {
        let rpc = checked_http_provider(url, MAINNET_ID).await?;
        let token = PermitToken::new(USDC.address, rpc);
        let pending = alloy::eips::BlockId::pending();
        let error = "Could not verify the USDC permit domain and nonce";
        let domain = token
            .DOMAIN_SEPARATOR()
            .block(pending)
            .call()
            .await
            .map_err(|_| error)?;
        let nonce = token
            .nonces(self.owner)
            .block(pending)
            .call()
            .await
            .map_err(|_| error)?;
        if domain != self.domain || nonce != self.nonce {
            return Err(error.into());
        }
        self.check_time()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_exact_short_lived_revocations_for_the_signer() {
        let owner = Address::repeat_byte(1);
        let request = json!({
            "types":{"Permit":[{"name":"owner","type":"address"},{"name":"spender","type":"address"},{"name":"value","type":"uint256"},{"name":"nonce","type":"uint256"},{"name":"deadline","type":"uint256"}]},
            "primaryType":"Permit",
            "domain":{"chainId":1,"name":"USD Coin","version":"2","verifyingContract":USDC.address},
            "message":{"owner":owner,"spender":Address::repeat_byte(2),"value":"0","nonce":"7","deadline":now()+120}
        });
        let check =
            |data: &Value| Revocation::review(data, 1, owner, &mut WalletConnectReview::default());
        assert!(check(&request).is_ok());
        assert!(check(&Value::String(request.to_string())).is_ok());
        for (pointer, value) in [
            ("/message/owner", json!(Address::repeat_byte(3))),
            ("/message/value", json!("1")),
            ("/message/deadline", json!(now())),
            ("/message/deadline", json!(now() + 600)),
            ("/domain/verifyingContract", json!(Address::repeat_byte(4))),
            ("/types/Permit/2/type", json!("uint128")),
        ] {
            let mut changed = request.clone();
            *changed.pointer_mut(pointer).unwrap() = value;
            assert!(check(&changed).is_err(), "{pointer}");
        }
    }
}
