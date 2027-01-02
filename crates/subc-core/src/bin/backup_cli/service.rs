//! The calls to the module that makes the backups, and what its refusals mean.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use serde_json::{json, Value};
use subc_client_rs::{
    CallError, CallOptions, ConsumerError, ConsumerOptions, SubcConsumer, SubscribeOptions,
    Subscription,
};
use subc_core::machine::Held;
use subc_protocol::{error_codes, BindIdentity, ErrorBody, RouteTarget};
use tokio::time::{sleep, Instant};

use super::{
    super::{
        ck_startup::decorate_error, discover_connection_file, machine_cli, response_budget,
        CkError, CK_HARNESS, CONTROL_RESPONSE_TIMEOUT,
    },
    state::Overview,
    words::as_sentence,
};

pub(super) const MODULE: &str = "engram";
pub(super) const NEEDS_NEWEST: &str =
    "Backup and Restore needs its newest version for this. Run: ck upgrade";

/// Time for a module that is just starting, as after an update.
const STARTING: Duration = Duration::from_secs(20);
/// `backup.run` answers when the backup has ended, and a first one can upload for hours.
const WHOLE_BACKUP: Duration = Duration::from_secs(24 * 60 * 60);
/// How often a call is sent in all when its answer gets lost.
const TRIES: u32 = 3;
const PAUSE_BETWEEN_TRIES: Duration = Duration::from_secs(1);
/// How long a broken watch is opened again before `ck` gives up.
const WATCH_AWAY: Duration = Duration::from_secs(60);

#[derive(Debug)]
pub(super) enum Failure {
    /// The module said no, in its own words.
    Refused(ErrorBody),
    /// The module doesn't let `ck` in, or doesn't know the operation.
    TooOld,
    /// The service has no route to the module.
    Away(ErrorBody),
    /// No answer came. Whether the module heard the call is unknown.
    Lost,
}

impl From<CallError> for Failure {
    fn from(error: CallError) -> Self {
        if let Some(body) = error.route_open_refusal() {
            return if is_too_old(&body.code) {
                Self::TooOld
            } else {
                Self::Away(body.clone())
            };
        }
        match error {
            CallError::Module(body) => match body.code.as_str() {
                code if is_too_old(code) => Self::TooOld,
                // The service's answers while it replaces the module, not the module's.
                error_codes::MODULE_RELOADING | error_codes::MODULE_WARMING => Self::Lost,
                _ => Self::Refused(body),
            },
            _ => Self::Lost,
        }
    }
}

fn is_too_old(code: &str) -> bool {
    matches!(
        code,
        "operator_carrier_required"
            | "caller_forbidden"
            | "management_bind_forbidden"
            | "unknown_method"
    )
}

pub(super) struct Service {
    client: SubcConsumer,
    subc: Option<PathBuf>,
}

impl Service {
    pub(super) async fn reach(subc: Option<&Path>) -> Result<Self, CkError> {
        let found = discover_connection_file(subc)
            .map_err(|error| decorate_error(error, false, subc))?
            .path;
        // The service tells a module which computer a call comes from. Only its
        // local endpoint proves that it's this one, and not every service has one.
        let client = match SubcConsumer::connect_local(&found, ConsumerOptions::default()).await {
            Err(ConsumerError::NoEndpoint { .. }) => {
                SubcConsumer::connect(&found, ConsumerOptions::default()).await
            }
            connected => connected,
        }
        .map_err(|error| {
            let error = CkError::Connection {
                path: found,
                source: error.to_string(),
            };
            decorate_error(error, false, subc)
        })?;
        let service = Self {
            client,
            subc: subc.map(Path::to_owned),
        };
        service.refuse_if_missing().await?;
        Ok(service)
    }

    /// Says at once that the module isn't there, instead of waiting for it as for one
    /// that is starting.
    async fn refuse_if_missing(&self) -> Result<(), CkError> {
        let Ok(catalog) = self.client.catalog_list().await else {
            return Ok(());
        };
        if catalog
            .modules
            .iter()
            .any(|entry| entry.module_id == MODULE)
        {
            return Ok(());
        }
        machine_cli::refuse_if_held(self.subc.as_deref()).await?;
        if self.is_installed().await == Some(false) {
            return Err(not_installed());
        }
        Ok(())
    }

    async fn is_installed(&self) -> Option<bool> {
        let roster = self.client.supervisor_list().await.ok()?;
        Some(roster.modules.iter().any(|row| row.module_id == MODULE))
    }

    async fn call(
        &self,
        method: &str,
        params: Value,
        patience: Duration,
    ) -> Result<Value, Failure> {
        let options = CallOptions {
            timeout: patience,
            route_retry_deadline: STARTING,
            ..CallOptions::default()
        };
        let body = json!({"method": method, "params": params}).to_string();
        let reply = self
            .client
            .call(target(), identity(), body.into_bytes(), options)
            .await?;
        // An answer that can't be read says as little as none.
        let mut reply: Value = serde_json::from_slice(&reply).map_err(|_| Failure::Lost)?;
        Ok(reply["result"].take())
    }

    pub(super) async fn read(&self, method: &str) -> Result<Value, Failure> {
        let patience = STARTING + CONTROL_RESPONSE_TIMEOUT;
        self.call(method, json!({}), patience).await
    }

    pub(super) async fn overview(&self) -> Result<Overview, CkError> {
        match self.read("backup.overview").await {
            Ok(reply) => Ok(Overview::new(reply)),
            Err(failure) => Err(self.explain(failure).await),
        }
    }

    /// Changes something, once. `params` carry a request key made for this one try of
    /// the person: when the answer gets lost, the same call goes out again, and the
    /// module then answers for the first one instead of doing it twice.
    pub(super) async fn change(&self, method: &str, mut params: Value) -> Result<Value, CkError> {
        params["requestKey"] = json!(new_request_key()?);
        let patience = CONTROL_RESPONSE_TIMEOUT + response_budget::operator();
        for tries_left in (0..TRIES).rev() {
            match self.call(method, params.clone(), patience).await {
                Err(Failure::Lost) if tries_left > 0 => sleep(PAUSE_BETWEEN_TRIES).await,
                Err(Failure::Lost) => break,
                Err(failure) => return Err(self.explain(failure).await),
                Ok(reply) => return Ok(reply),
            }
        }
        Err(CkError::Message(
            "Backup and Restore didn't confirm this, so it isn't clear whether it was done. To see, run: ck backup"
                .into(),
        ))
    }

    /// One whole backup. It has no request key, so it's never sent a second time.
    pub(super) async fn run_backup(&self) -> Result<Value, Failure> {
        self.call("backup.run", json!({}), WHOLE_BACKUP).await
    }

    pub(super) fn watch(&self) -> Watch<'_> {
        Watch {
            service: self,
            stream: None,
            away_since: None,
        }
    }

    pub(super) async fn explain(&self, failure: Failure) -> CkError {
        match failure {
            Failure::Refused(body) => refusal(&body),
            Failure::TooOld => CkError::Message(NEEDS_NEWEST.into()),
            Failure::Lost => CkError::Message(
                "Backup and Restore doesn't answer. To see what is wrong, run: ck doctor".into(),
            ),
            Failure::Away(body) => {
                if let Some(held) = Held::in_refusal(&body) {
                    return machine_cli::held_refusal(held);
                }
                if self.is_installed().await == Some(false) {
                    return not_installed();
                }
                CkError::Message(
                    "Backup and Restore isn't running. To see why, run: ck health".into(),
                )
            }
        }
    }
}

/// Follows what the module says about the backup, also over a restart of the module.
pub(super) struct Watch<'a> {
    service: &'a Service,
    stream: Option<Subscription>,
    away_since: Option<Instant>,
}

impl Watch<'_> {
    /// The next overview. The first one is the current one. Nothing is lost when this is
    /// dropped before it is done.
    pub(super) async fn next(&mut self) -> Result<Overview, CkError> {
        loop {
            let failure = match &mut self.stream {
                Some(stream) => match stream.events().recv().await {
                    Some(item) => {
                        self.away_since = None;
                        if let Ok(item) = serde_json::from_slice(&item) {
                            return Ok(Overview::new(item));
                        }
                        continue;
                    }
                    None => match stream.closed().await {
                        Ok(()) => Failure::Lost,
                        Err(error) => error.into(),
                    },
                },
                None => match self.open().await {
                    Ok(stream) => {
                        self.stream = Some(stream);
                        continue;
                    }
                    Err(error) => error.into(),
                },
            };
            self.stream = None;
            let away_since = *self.away_since.get_or_insert_with(Instant::now);
            let may_come_back = matches!(failure, Failure::Lost | Failure::Away(_));
            if !may_come_back || away_since.elapsed() > WATCH_AWAY {
                return Err(self.service.explain(failure).await);
            }
            sleep(PAUSE_BETWEEN_TRIES).await;
        }
    }

    async fn open(&self) -> Result<Subscription, CallError> {
        let options = SubscribeOptions {
            route_retry_deadline: STARTING,
            ..SubscribeOptions::default()
        };
        let body = json!({"method": "backup.overview_watch", "params": {}}).to_string();
        self.service
            .client
            .subscribe(target(), identity(), body.into_bytes(), options)
            .await
    }
}

fn target() -> RouteTarget {
    RouteTarget::ManagementSurface {
        module_id: MODULE.to_owned(),
    }
}

fn identity() -> BindIdentity {
    BindIdentity::new(CK_HARNESS, "backup")
}

fn new_request_key() -> Result<String, CkError> {
    let mut random = [0_u8; 16];
    getrandom::fill(&mut random)
        .map_err(|_| CkError::Message("This computer gave no random number.".into()))?;
    Ok(format!("{:032x}", u128::from_be_bytes(random)))
}

fn not_installed() -> CkError {
    CkError::Message(
        "Backup and Restore isn't installed on this computer. To add it, run: ck setup --choose"
            .into(),
    )
}

/// The module's own sentence. Some refusals repeat their code instead of one.
fn refusal(body: &ErrorBody) -> CkError {
    let said = subc_core::refusal_text(body);
    let sentence = if said.trim().contains(' ') {
        as_sentence(&said)
    } else {
        body.detail
            .as_ref()
            .and_then(cortexkit_causes::Causes::from_object)
            .and_then(|causes| subc_core::prompt_words::cause_line(MODULE, &causes.into_vec()))
            .unwrap_or_else(|| "Backup and Restore refused this and didn't say why.".into())
    };
    CkError::Rejected {
        message: sentence,
        code: Some(body.code.clone()),
    }
}
