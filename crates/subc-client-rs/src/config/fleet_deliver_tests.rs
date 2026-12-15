use super::*;
use crate::{
    stand_in::{serve_against_stand_in_with_ops, Served},
    HandlerOutcome, RequestCtx,
};
use serde_json::{json, Value};
use std::time::Duration;
use subc_protocol::fleet_settings::{FleetDeliverRecord, FleetRecordState};
use subc_transport::{read_frame, write_frame};
use tokio::{io::DuplexStream, time::timeout};

const TEST_WAIT: Duration = Duration::from_secs(2);

struct Echo;

#[async_trait::async_trait]
impl ModuleHandler for Echo {
    async fn handle(&self, _: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
        HandlerOutcome::Response(body)
    }
}

fn delivery() -> FleetDeliverRequest {
    FleetDeliverRequest {
        fleet_id: "test-fleet".into(),
        devices: vec![],
        records: vec![FleetDeliverRecord {
            container_b64url: "e30".into(),
            payload_b64url: "bnVsbA".into(),
        }],
    }
}

async fn recv_delivery(daemon: &mut DuplexStream) -> Frame {
    let request = timeout(TEST_WAIT, read_frame(daemon))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(request.header.ty, FrameType::Request);
    assert_eq!(request.header.channel, 0);
    assert_eq!(request.header.epoch, 0);
    assert_ne!(request.header.corr, 0);
    assert_eq!(
        serde_json::from_slice::<Value>(&request.body).unwrap(),
        json!({
            "op": "config.fleet_deliver",
            "fleet_id": "test-fleet",
            "devices": [],
            "records": [{"container_b64url": "e30", "payload_b64url": "bnVsbA"}]
        })
    );
    request
}

async fn exchange(
    ty: FrameType,
    body: Value,
) -> Result<FleetDeliverResponse, ConfigFleetDeliverError> {
    let Served {
        mut daemon,
        handle,
        serve,
    } = serve_against_stand_in_with_ops(|_| Echo, &[FLEET_DELIVER_OP]).await;
    let (result, ()) = tokio::join!(
        timeout(TEST_WAIT, handle.config_fleet_deliver(delivery())),
        async {
            let request = recv_delivery(&mut daemon).await;
            let reply = Frame::build(
                ty,
                crate::control_flags(),
                0,
                0,
                request.header.corr,
                serde_json::to_vec(&body).unwrap(),
            )
            .unwrap();
            write_frame(&mut daemon, &reply).await.unwrap();
        }
    );
    drop(daemon);
    timeout(TEST_WAIT, serve).await.unwrap().unwrap().unwrap();
    result.unwrap()
}

#[tokio::test]
async fn fleet_deliver_decodes_record_results() {
    let response = exchange(
        FrameType::Response,
        json!({"op": "config.fleet_deliver", "results": [
            {"record_id": "record-1", "state": "waiting", "reason": "guard_unavailable"}
        ]}),
    )
    .await
    .unwrap();
    assert_eq!(response.results.len(), 1);
    assert_eq!(response.results[0].record_id, "record-1");
    assert_eq!(response.results[0].state, FleetRecordState::Waiting);
    assert_eq!(
        response.results[0].reason.as_deref(),
        Some("guard_unavailable")
    );
}

#[tokio::test]
async fn fleet_deliver_preserves_daemon_refusal() {
    let result = exchange(
        FrameType::Error,
        json!({"code": "fleet_caller_not_permitted", "message": "only the registry may deliver"}),
    )
    .await;
    let Err(ConfigFleetDeliverError::Refused(body)) = result else {
        panic!("expected the daemon's refusal, got {result:?}");
    };
    assert_eq!(body.code, "fleet_caller_not_permitted");
    assert_eq!(body.message, "only the registry may deliver");
}

#[tokio::test(start_paused = true)]
async fn fleet_deliver_not_advertised_sends_nothing() {
    let Served {
        mut daemon,
        handle,
        serve,
    } = serve_against_stand_in_with_ops(|_| Echo, &[CONFIG_GET_OP]).await;
    let (result, received) = tokio::join!(
        timeout(TEST_WAIT, handle.config_fleet_deliver(delivery())),
        timeout(TEST_WAIT, read_frame(&mut daemon))
    );
    assert!(matches!(
        result,
        Ok(Err(ConfigFleetDeliverError::NotAdvertised))
    ));
    assert!(received.is_err(), "unadvertised delivery sent a frame");
    drop(daemon);
    timeout(TEST_WAIT, serve).await.unwrap().unwrap().unwrap();
}

#[tokio::test]
async fn fleet_deliver_connection_lost_after_request_is_outcome_unknown() {
    let Served {
        mut daemon,
        handle,
        serve,
    } = serve_against_stand_in_with_ops(|_| Echo, &[FLEET_DELIVER_OP]).await;
    let (result, ()) = tokio::join!(
        timeout(TEST_WAIT, handle.config_fleet_deliver(delivery())),
        async {
            recv_delivery(&mut daemon).await;
            drop(daemon);
        }
    );
    assert!(matches!(
        result,
        Ok(Err(ConfigFleetDeliverError::ConnectionLost))
    ));
    timeout(TEST_WAIT, serve).await.unwrap().unwrap().unwrap();
}

#[tokio::test]
async fn fleet_deliver_rejects_malformed_reply() {
    let result = exchange(
        FrameType::Response,
        json!({"op": "config.fleet_deliver", "results": "not a list"}),
    )
    .await;
    assert!(matches!(result, Err(ConfigFleetDeliverError::Protocol(_))));
}
