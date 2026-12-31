use std::{path::PathBuf, time::Duration};

use serde_json::{json, Value};
use subc_control::{ClientControlRequest, ClientControlResponse};
use subc_core::setup::own_apps::{Transport, WireFailure};
use subc_core::setup::presentation::{self, SetupLog};
use subc_protocol::{error_codes, ErrorBody, FrameType, RouteTarget};
use tokio::time::{self, Instant};

use super::super::{discover_connection_file, open_target, CkClient, CkError};

pub(super) struct Connection {
    publication: PathBuf,
    client: Option<CkClient>,
    log: Log,
}

/// A person reads one sentence. Which call failed, and with what code, goes
/// into the setup log, for a command that changes something.
enum Log {
    Off,
    AtFirstFailure,
    Open(SetupLog),
}

impl Log {
    fn note(&mut self, call: &str, failure: &str) {
        let line = format!("ck connect: {call}: {failure}");
        if presentation::is_listening() {
            return presentation::log(line);
        }
        if matches!(self, Self::AtFirstFailure) {
            *self = SetupLog::create().map_or(Self::Off, Self::Open);
        }
        if let Self::Open(log) = self {
            let _ = log.line(&line);
        }
    }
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
            log: Log::Off,
        })
    }

    pub(super) fn with_log(mut self) -> Self {
        self.log = Log::AtFirstFailure;
        self
    }

    pub(super) fn log_path(&self) -> Option<&std::path::Path> {
        match &self.log {
            Log::Open(log) => Some(log.path()),
            _ => None,
        }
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

/// How long to wait for a part that is starting, as after the computer's start or an update.
const STARTING: Duration = Duration::from_secs(30);

fn is_starting(code: &str) -> bool {
    matches!(
        code,
        error_codes::MODULE_WARMING | error_codes::MODULE_RELOADING
    )
}

struct RouteFailure(WireFailure);

impl From<CkError> for RouteFailure {
    fn from(_: CkError) -> Self {
        Self(WireFailure::NoReply)
    }
}

/// Move requests use the installer-only route. The management surface lists
/// their names for compatibility checks, but Setup doesn't send them there.
fn target(module: &str, method: &str) -> RouteTarget {
    let module_id = module.to_owned();
    if method.starts_with("app_move.") {
        RouteTarget::InternalService {
            module_id,
            service_id: "mc-app-move/v1".to_owned(),
        }
    } else {
        RouteTarget::ManagementSurface { module_id }
    }
}

fn refusal(body: &[u8]) -> WireFailure {
    serde_json::from_slice::<ErrorBody>(body).map_or(WireFailure::NoReply, |error| {
        WireFailure::Reported {
            code: error.code,
            message: error.message,
        }
    })
}

impl Connection {
    async fn request(
        &mut self,
        module: &str,
        method: &str,
        params: Value,
        budget: Duration,
    ) -> Result<Value, WireFailure> {
        let ready_by = Instant::now() + STARTING;
        let mut deadline = Instant::now() + budget;
        let mut client = self.take_client(deadline).await?;
        let route = loop {
            let opened = time::timeout_at(
                deadline,
                open_target(&mut client, target(module, method), "setup-connect"),
            )
            .await
            .map_err(|_| WireFailure::NotSent)?;
            match opened {
                Ok(route) => break route,
                // Without a route the part has heard nothing yet, so asking again
                // is safe. The call itself then gets its whole time.
                Err(CkError::Rejected {
                    code: Some(code), ..
                }) if is_starting(&code) && Instant::now() < ready_by => {
                    time::sleep(Duration::from_millis(500)).await;
                    deadline = Instant::now() + budget;
                }
                Err(CkError::Rejected {
                    code: Some(code), ..
                }) => return Err(WireFailure::Refused(code)),
                Err(_) => return Err(WireFailure::NotSent),
            }
        };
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

    async fn control_request(
        &mut self,
        body: Value,
        budget: Duration,
    ) -> Result<Value, WireFailure> {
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
}

impl Transport for Connection {
    fn note(&mut self, step: &str, found: &str) {
        self.log.note(step, found);
    }

    async fn module(
        &mut self,
        module: &str,
        method: &str,
        params: Value,
        budget: Duration,
    ) -> Result<Value, WireFailure> {
        let reply = self.request(module, method, params, budget).await;
        let failure = match &reply {
            Err(WireFailure::Refused(code) | WireFailure::Reported { code, .. }) => {
                Some(code.clone())
            }
            Err(failure) => Some(format!("{failure:?}")),
            // A part can also refuse inside an ordinary reply.
            Ok(reply) => reply["error"]["code"].as_str().map(str::to_owned),
        };
        if let Some(failure) = failure {
            self.log.note(&format!("{module} {method}"), &failure);
        }
        reply
    }

    async fn control(&mut self, body: Value, budget: Duration) -> Result<Value, WireFailure> {
        let operation = body["op"].as_str().unwrap_or("control").to_owned();
        let reply = self.control_request(body, budget).await;
        match &reply {
            Err(WireFailure::Refused(code) | WireFailure::Reported { code, .. }) => {
                self.log.note(&operation, code)
            }
            Err(failure) => self.log.note(&operation, &format!("{failure:?}")),
            Ok(_) => (),
        }
        reply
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
