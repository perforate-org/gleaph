//! Caller guards for vector-canister entrypoints.

/// Production vector-canister accepts guarded admin calls and reads from the configured router
/// only. Native unit tests call the store directly.
pub fn guard_router_canister() -> Result<(), String> {
    use candid::Principal;
    use ic_cdk::api::msg_caller;

    let caller = msg_caller();
    if caller == Principal::anonymous() {
        return Err("anonymous caller is not the configured router canister".to_string());
    }
    match crate::store::router() {
        Some(router) if router == caller => Ok(()),
        router => Err(format!(
            "caller {caller} is not the configured router canister {router:?}"
        )),
    }
}
