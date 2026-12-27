use alloy::{primitives::Address, sol_types::SolCall};
use clear_signing::{
    Descriptor, DisplayEntry, EmptyDataProvider, ResolvedDescriptor, TransactionContext,
};

use super::policy::MAINNET_ID;

/// Alloy's encoding of the decoded call, without any attribution suffix.
/// Protocol checks must succeed before passing it to the descriptor renderer.
pub(super) struct ReencodedCalldata(Vec<u8>);

impl ReencodedCalldata {
    pub(super) fn from_call(call: &impl SolCall) -> Self {
        Self(call.abi_encode())
    }
}

/// Descriptors supply presentation only. Callers must check the rendered field
/// against the decoded argument and fall back to that argument on mismatch.
pub(super) async fn field(
    descriptor: &str,
    chain: u32,
    target: Address,
    calldata: &ReencodedCalldata,
) -> Option<(String, String)> {
    if chain != MAINNET_ID {
        return None;
    }
    let address = target.to_checksum(None);
    let descriptor = ResolvedDescriptor {
        descriptor: Descriptor::from_json(descriptor).ok()?,
        chain_id: u64::from(chain),
        address: address.clone(),
    };
    let outcome = clear_signing::format_calldata(
        &[descriptor],
        &TransactionContext {
            chain_id: u64::from(chain),
            to: &address,
            calldata: &calldata.0,
            value: None,
            from: None,
            implementation_address: None,
        },
        &EmptyDataProvider,
    )
    .await
    .ok()?;
    if !outcome.is_clear_signed() || !outcome.diagnostics().is_empty() {
        return None;
    }
    let [DisplayEntry::Item(item)] = outcome.model().entries.as_slice() else {
        return None;
    };
    Some((item.label.clone(), item.value.clone()))
}
