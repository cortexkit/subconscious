use std::{path::PathBuf, time::Duration};

use serde_json::{json, Value};
use subc_control::{ClientControlRequest, ClientControlResponse};
use subc_core::setup::own_apps::{Transport, WireFailure};
use subc_protocol::{ErrorBody, FrameType};
use tokio::time::{self, Instant};

use super::super::{discover_connection_file, open_management, CkClient, CkError};

pub(super) struct Connection {
    publication: PathBuf,
    client: Option<CkClient>,
}

impl Connection {
    pub(super) async fn open(publication: Option<&std::path::Path>) -> Result<Self, WireFailure> {
        let resolved = discover_connection_file(publication).map_err(|_| WireFailure::NotSent)?;
        let client = CkClient::connect_owner_local(resolved, "connect")
            .await
            .map_err(|_| WireFailure::NotSent)?;
        Ok(Self {
            publication: client.path.clone(),
            client: Some(client),
        })
    }

    // Keep ownership of the socket in each request future. Cancelling a read
    // can leave part of a frame behind; don't try to read another one from it.
    async fn take_client(&mut self, deadline: Instant) -> Result<CkClient, WireFailure> {
        match self.client.take() {
            Some(client) => Ok(client),
            None => time::timeout_at(deadline, Self::open(Some(&self.publication)))
                .await
                .map_err(|_| WireFailure::NotSent)??
                .client
                .ok_or(WireFailure::NotSent),
        }
    }
}

struct RouteFailure(WireFailure);

impl From<CkError> for RouteFailure {
    fn from(_: CkError) -> Self {
        Self(WireFailure::NoReply)
    }
}

fn refusal(body: &[u8]) -> WireFailure {
    serde_json::from_slice::<ErrorBody>(body).map_or(WireFailure::NoReply, |error| {
        WireFailure::Refused(error.code)
    })
}

impl Transport for Connection {
    async fn module(
        &mut self,
        module: &str,
        method: &str,
        params: Value,
        budget: Duration,
    ) -> Result<Value, WireFailure> {
        let deadline = Instant::now() + budget;
        let mut client = self.take_client(deadline).await?;
        let route = time::timeout_at(
            deadline,
            open_management(&mut client, module, "setup-connect"),
        )
        .await
        .map_err(|_| WireFailure::NotSent)?
        .map_err(|error| match error {
            CkError::Rejected {
                code: Some(code), ..
            } => WireFailure::Refused(code),
            _ => WireFailure::NotSent,
        })?;
        if Instant::now() >= deadline {
            return Err(WireFailure::NotSent);
        }
        let response = time::timeout_at(
            deadline,
            client.route_request_value_with_error(
                route,
                json!({"method":method, "params":params}),
                budget,
                |body| RouteFailure(refusal(body)),
            ),
        )
        .await
        .map_err(|_| WireFailure::NoReply)?
        .map_err(|failure| failure.0);
        if !matches!(response, Err(WireFailure::NoReply))
            && time::timeout_at(deadline, client.route_goodbye(route))
                .await
                .is_ok()
        {
            self.client = Some(client);
        }
        response
    }

    async fn control(&mut self, body: Value, budget: Duration) -> Result<Value, WireFailure> {
        let deadline = Instant::now() + budget;
        let mut client = self.take_client(deadline).await?;
        if Instant::now() >= deadline {
            return Err(WireFailure::NotSent);
        }
        let frame = time::timeout_at(deadline, client.rpc_frame_with_timeout(body, budget))
            .await
            .map_err(|_| WireFailure::NoReply)?
            .map_err(|_| WireFailure::NoReply)?;
        let response = match frame.header.ty {
            FrameType::Response => {
                serde_json::from_slice(&frame.body).map_err(|_| WireFailure::NoReply)
            }
            FrameType::Error => Err(refusal(&frame.body)),
            _ => Err(WireFailure::NoReply),
        };
        if !matches!(response, Err(WireFailure::NoReply)) {
            self.client = Some(client);
        }
        response
    }

    async fn restart(&mut self, module: &str) -> Result<(), WireFailure> {
        let body = serde_json::to_value(ClientControlRequest::SupervisorRestart {
            module_id: module.into(),
            drain_timeout_ms: None,
        })
        .map_err(|_| WireFailure::NotSent)?;
        // The daemon may ask for approval. A successful response initiates
        // the drain; the config transaction separately waits for delivery.
        let budget =
            super::super::CONTROL_RESPONSE_TIMEOUT + super::super::response_budget::operator();
        let reply = self.control(body, budget).await?;
        match serde_json::from_value(reply) {
            Ok(ClientControlResponse::SupervisorAck {
                module_id,
                applied: true,
            }) if module_id == module => Ok(()),
            _ => Err(WireFailure::NoReply),
        }
    }
}
