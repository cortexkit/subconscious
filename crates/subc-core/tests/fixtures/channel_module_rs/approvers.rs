use super::*;
use serde_json::Value;
use subc_protocol::approver::*;
use subc_protocol::update_consent as consent;

pub(super) async fn question(ctx: &RequestCtx, body: &[u8]) -> HandlerOutcome {
    let question = if body == b"new identity" {
        subc_client_rs::OperatorQuestion::new(
            "Give this computer a new identity in Connected Devices? Every pairing on it ends.",
        )
        .start_approver_list_anew()
    } else {
        let pairing: ApproverPairing = serde_json::from_slice(body).unwrap();
        subc_client_rs::OperatorQuestion::new("pair the phone Example Phone")
            .enrollment()
            .approver_pairing(pairing)
    };
    let result = ctx
        .module_handle()
        .ask_operator(question, &ctx.route_handle())
        .await;
    HandlerOutcome::Response(serde_json::to_vec(&json!({"confirmed": result.is_ok()})).unwrap())
}

async fn request(handle: &ModuleHandle, request: Value) -> Result<Value, ScopeCallError> {
    match request["op"].as_str().unwrap() {
        TAKE_OVER_OP => {
            let reply = handle
                .approver_take_over(serde_json::from_value(request).unwrap())
                .await?;
            Ok(serde_json::to_value(reply).unwrap())
        }
        OFFER_OP => {
            let request: OfferRequest = serde_json::from_value(request).unwrap();
            let result = handle.approver_offer(request.device).await?;
            Ok(json!(OfferReply::new(result)))
        }
        END_OP => {
            let request: EndRequest = serde_json::from_value(request).unwrap();
            let removed = handle.approver_end(request.what).await?;
            Ok(json!(EndReply::new(removed)))
        }
        ANNOUNCED_OP => {
            let request: AnnouncedRequest = serde_json::from_value(request).unwrap();
            handle.approver_announced(request.id).await?;
            Ok(json!({"op": ANNOUNCED_OP}))
        }
        consent::ACCEPT_OP => {
            let request: consent::AcceptRequest = serde_json::from_value(request).unwrap();
            Ok(json!(
                handle
                    .updates_accept(
                        &request.device,
                        &request.pairing_id,
                        &request.plan_digest,
                        &request.approval.statement,
                        &request.approval.signature
                    )
                    .await?
            ))
        }
        consent::START_OP => {
            let request: consent::StartRequest = serde_json::from_value(request).unwrap();
            Ok(json!(
                handle
                    .updates_start(&request.device, &request.pairing_id, &request.plan_digest)
                    .await?
            ))
        }
        _ => unreachable!("unknown approval fixture request"),
    }
}

pub(super) async fn serve(root: PathBuf, handle: ModuleHandle) {
    let command = root.join("approver-command");
    loop {
        if let Ok(bytes) = fs::read(&command) {
            fs::remove_file(&command).unwrap();
            let response = match request(&handle, serde_json::from_slice(&bytes).unwrap()).await {
                Ok(body) => body,
                Err(ScopeCallError::Refused { code, .. }) => json!({"code":code}),
                Err(error) => json!({"error":error.to_string()}),
            };
            let staging = root.join("approver-result-staging");
            fs::write(&staging, serde_json::to_vec(&response).unwrap()).unwrap();
            fs::rename(staging, root.join("approver-result")).unwrap();
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
