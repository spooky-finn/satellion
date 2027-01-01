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

fn request(topic: &str, id: u32, expires_at: u32) -> WalletConnectRequest {
    WalletConnectRequest {
        topic: topic.into(),
        id: id.to_string(),
        handle: format!("{id:032x}"),
        chain: 1,
        method: "sign".into(),
        verified_origin: Some("https://swap.example".into()),
        params_json: "[]".into(),
        expires_at,
    }
}

#[test]
fn rejected_ids_reserve_capacity_only_on_their_grant_until_expiry() {
    let topic = "1".repeat(64);
    let other = "2".repeat(64);
    let mut state = connected(&topic);
    state.authorize(grant(&other), ACCOUNT, 1).unwrap();
    for id in 1..=128 {
        let call = request(&topic, id, 120);
        let preparation = state.begin_request(&call, ACCOUNT, 1).unwrap();
        state.reject(&call.handle);
        assert!(preparation.cancelled.is_cancelled());
    }
    let next = request(&topic, 129, 240);
    assert!(state.begin_request(&next, ACCOUNT, 1).is_err());
    let independent = request(&other, 1, 240);
    state.begin_request(&independent, ACCOUNT, 1).unwrap();
    state.reject(&independent.handle);
    state.begin_request(&next, ACCOUNT, 120).unwrap();
}

#[test]
fn failed_preparation_releases_review_but_not_the_reserved_id() {
    let topic = "1".repeat(64);
    let mut state = connected(&topic);
    let call = request(&topic, 1, 120);
    let preparation = state.begin_request(&call, ACCOUNT, 1).unwrap();
    let result = state.finish_request(&preparation, Err("failed".into()), |_| ());
    assert_eq!(result, Err("failed".into()));
    assert!(preparation.cancelled.is_cancelled());
    assert!(state.begin_request(&call, ACCOUNT, 1).is_err());
    state
        .begin_request(&request(&topic, 2, 120), ACCOUNT, 1)
        .unwrap();
}

#[test]
fn walletconnect_grant_replacement_discards_stale_requests() {
    let topic = "1".repeat(64);
    let request = request(&topic, 2, 120);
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
    let mut state = connected(&topic);
    let prepare = |state: &mut State, expires_at, now, handle: &str| {
        let mut call = request(&topic, 2, expires_at);
        call.handle = handle.into();
        let preparation = state.begin_request(&call, ACCOUNT, now).unwrap();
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
    state.finish_approval(&expired, Some(99));
    assert_eq!(
        state.publication(&topic, "2", &new_handle, ACCOUNT, 120),
        Ok(None)
    );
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
    let request = request(&topic, 1, 9);
    assert!(state.begin_request(&request, ACCOUNT, 9).is_err());
}

#[test]
fn request_verification_requires_matching_sdk_origins_and_normalizes_default_ports() {
    let topic = "1".repeat(64);
    let mut state = connected(&topic);
    let mut request = request(&topic, 1, 61);
    request.verified_origin = Some("https://SWAP.example:443".into());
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
    assert!(peer.contains("WalletConnect Verify via isolated SDK"));
    request.id = "2".into();
    request.verified_origin = None;
    assert!(state.begin_request(&request, ACCOUNT, 1).is_err());
    state.disconnect(&topic);
    let metadata_claim = serde_json::from_value(json!({
        "topic": topic, "address": ACCOUNT.to_string(), "origin": "https://swap.example", "verified": true,
        "expires_at": 121, "chains": [{"id": 1, "methods": ["sign"], "events": []}],
    })).unwrap();
    assert!(state.authorize(metadata_claim, ACCOUNT, 1).is_err());
    request.verified_origin = Some("https://swap.example".into());
    assert!(state.begin_request(&request, ACCOUNT, 1).is_err());
}
