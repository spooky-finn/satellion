use std::{collections::VecDeque, sync::Mutex};

use alloy::{
    primitives::{Address, B256, TxKind, U256, keccak256},
    rpc::types::TransactionRequest,
};

const MAX_UNCERTAIN: usize = 32;
static UNCERTAIN: Mutex<VecDeque<(TransactionIntent, B256)>> = Mutex::new(VecDeque::new());

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct TransactionIntent {
    chain: u32,
    sender: Address,
    target: Address,
    value: U256,
    calldata: B256,
}

impl TransactionIntent {
    pub(super) fn new(chain: u32, sender: Address, tx: &TransactionRequest) -> Option<Self> {
        let TxKind::Call(target) = tx.to? else {
            return None;
        };
        Some(Self {
            chain,
            sender,
            target,
            value: tx.value.unwrap_or_default(),
            calldata: keccak256(tx.input.input()?),
        })
    }

    pub(super) fn previous_broadcast(&self) -> Option<B256> {
        UNCERTAIN
            .lock()
            .expect("broadcast history lock")
            .iter()
            .find_map(|(intent, hash)| (intent == self).then_some(*hash))
    }

    pub(super) fn remember_broadcast(&self, hash: B256) {
        let mut recent = UNCERTAIN.lock().expect("broadcast history lock");
        recent.retain(|(intent, _)| intent != self);
        if recent.len() == MAX_UNCERTAIN {
            recent.pop_back();
        }
        recent.push_front((*self, hash));
    }
}
