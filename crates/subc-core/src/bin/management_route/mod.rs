//! Opening a management route to a module on a connected client.

use super::{
    BindIdentity, CkClient, CkError, ClientControlRequest, ClientControlResponse, RouteHandle,
    RouteTarget, CK_HARNESS,
};

pub(super) async fn open_management(
    client: &mut CkClient,
    module_id: &str,
    purpose: &str,
) -> Result<RouteHandle, CkError> {
    let target = RouteTarget::ManagementSurface {
        module_id: module_id.to_string(),
    };
    open_target(client, target, purpose).await
}

/// Like [`open_management`], for a module that serves an operation elsewhere.
pub(super) async fn open_target(
    client: &mut CkClient,
    target: RouteTarget,
    purpose: &str,
) -> Result<RouteHandle, CkError> {
    let request = ClientControlRequest::RouteOpen {
        busy_refusals: None,
        target,
        identity: BindIdentity::new(CK_HARNESS, purpose),
        consumer_identity: None,
        consumer_capabilities: None,
        role_versions: None,
        admission_facts: None,
        scope: None,
    };
    let value = client.rpc_value(request).await?;
    match serde_json::from_value::<ClientControlResponse>(value)? {
        ClientControlResponse::RouteOpen {
            route_channel,
            route_epoch,
            ..
        } => Ok(RouteHandle {
            channel: route_channel,
            epoch: route_epoch,
        }),
        other => Err(CkError::Message(format!(
            "unexpected route.open response: {other:?}"
        ))),
    }
}
