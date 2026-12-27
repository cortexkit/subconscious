//! `connectors.list` and `connectors.watch`: the configured servers as rows of
//! the app's Connectors page.
//!
//! Rows are built from settings and from what the adapter already knows.
//! Answering starts no server and never looks at the person's folders, so it
//! can't make the system ask the person for permission.

use std::{
    collections::{BTreeSet, HashSet},
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use subc_client_rs::{
    HandlerOutcome, RequestClass, RequestCtx, RequestPools, RouteBindRequest, RouteHandle,
};
use subc_protocol::Principal;
use tokio::sync::watch;

use super::{
    AdapterHandler, AdapterRefusal, Changes, ConfiguredServer, ServerStatus, SpawnFailureCause,
    MODULE_WARMING, SETTINGS_WARMING,
};
use crate::{
    confinement::{AccessChoice, AccessReason},
    registry::{Access, EnvironmentValue, ServerConfig},
    settings::MODULE_ID,
};

pub const CONNECTORS_LIST: &str = "connectors.list";
pub const CONNECTORS_WATCH: &str = "connectors.watch";

/// The desktop app's name in the daemon's table of apps it can recognise.
const DESKTOP_APP: &str = "alfonso-desktop";

/// How long a reader waits for the first check of the Access choices.
const ACCESS_CHOICES_WAIT: Duration = Duration::from_secs(2);

/// Changes that follow each other within this time cause one notice.
const NOTICE_DELAY: Duration = Duration::from_millis(250);

/// Open watches at one time. They have their own handler slots, so watches can
/// never keep a tool call waiting.
const OPEN_WATCHES: usize = 32;

/// Whether this route may read the rows. Everything it looks at was stated by
/// the daemon or, for the harness, by the module the daemon vouches for.
pub(super) fn admits(request: &RouteBindRequest) -> bool {
    // A stamped route acts for an agent, a workflow or another computer's
    // program, never for the person looking at the page.
    if request.scope.is_some() {
        return false;
    }
    let desktop = request
        .peer
        .operator_app
        .as_ref()
        .is_some_and(|app| app.app == DESKTOP_APP);
    let reserved = match &request.principal {
        Some(Principal::Reserved { module_id }) => match module_id.as_str() {
            "cingulate" => true,
            "callosum" => is_phone(&request.identity.harness),
            _ => false,
        },
        _ => false,
    };
    desktop || reserved || development_admits_direct(request)
}

/// A paired phone. Its simulator has the prefix `fed-sim:` and isn't one.
fn is_phone(harness: &str) -> bool {
    harness
        .strip_prefix("fed-phone:")
        .is_some_and(|fingerprint| {
            fingerprint.len() == 32
                && fingerprint
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        })
}

/// Released daemons don't recognise the desktop app yet, so a development build
/// can let any local program read the rows. Release builds leave the feature off.
fn development_admits_direct(request: &RouteBindRequest) -> bool {
    cfg!(feature = "dev-connectors-direct") && matches!(request.principal, Some(Principal::Direct))
}

/// The connectors operation a request names, in either of its two forms:
/// `{"op": …}` as for the adapter's other operations, or `{"method": …,
/// "params": {}}`, the only form a paired phone's request can have.
pub(super) fn operation(request: &Value) -> Option<&'static str> {
    let named = request
        .get("op")
        .or_else(|| request.get("method"))
        .and_then(Value::as_str);
    [CONNECTORS_LIST, CONNECTORS_WATCH]
        .into_iter()
        .find(|operation| Some(*operation) == named)
}

/// The parsed request, if it asks for a watch.
pub(super) fn watch_request(body: &[u8]) -> Option<Value> {
    // Tool calls can be megabytes long, so look before parsing.
    let name = CONNECTORS_WATCH.as_bytes();
    if !body.windows(name.len()).any(|bytes| bytes == name) {
        return None;
    }
    let request = serde_json::from_slice(body).ok()?;
    (operation(&request) == Some(CONNECTORS_WATCH)).then_some(request)
}

pub(super) fn request_pools() -> RequestPools {
    RequestPools::new().with_long_held(OPEN_WATCHES, |body| {
        // This runs on the task that reads the connection. A real watch request
        // is short, and a padded one only loses its place in this pool.
        if body.len() <= 256 && watch_request(body).is_some() {
            RequestClass::long_held().with_op(CONNECTORS_WATCH)
        } else {
            RequestClass::default_pool()
        }
    })
}

/// Ends every open watch when the daemon stops the adapter.
pub(super) struct Watching {
    allowed: watch::Sender<bool>,
    /// Tells a watcher that the adapter, and with it the count, started anew.
    epoch: String,
}

impl Watching {
    pub(super) fn new() -> Self {
        let started = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let unique = format!("{}:{}", std::process::id(), started.as_nanos());
        Self {
            allowed: watch::Sender::new(true),
            epoch: format!("{:x}", Sha256::digest(unique))[..32].to_string(),
        }
    }

    pub(super) fn end_all(&self) {
        self.allowed.send_replace(false);
    }

    pub(super) fn allow(&self) {
        self.allowed.send_replace(true);
    }

    async fn ended(&self) {
        let mut allowed = self.allowed.subscribe();
        let _ = allowed.wait_for(|allowed| !allowed).await;
    }
}

impl AdapterHandler {
    pub(super) async fn connectors_list(
        &self,
        route: Option<RouteHandle>,
        request: &Value,
    ) -> HandlerOutcome {
        if let Some(refusal) = self.connectors_refusal(route, request, CONNECTORS_LIST) {
            return refusal;
        }
        let confinement = &self.lifecycle.confinement;
        if confinement.known_access_choices().is_none() {
            let check = confinement.probe_in_background();
            let _ = tokio::time::timeout(ACCESS_CHOICES_WAIT, check).await;
        }
        let reply = self.connectors();
        HandlerOutcome::Response(serde_json::to_vec(&reply).expect("connector rows serialize"))
    }

    fn connectors_refusal(
        &self,
        route: Option<RouteHandle>,
        request: &Value,
        operation: &str,
    ) -> Option<HandlerOutcome> {
        let admitted = route.is_some_and(|route| {
            self.connector_routes
                .lock()
                .expect("connector routes lock")
                .contains(&route)
        });
        if !admitted {
            return Some(HandlerOutcome::Error {
                code: "not admitted".to_string(),
                message: format!(
                    "{operation} answers only the desktop app, a paired phone and reserved:cingulate"
                ),
            });
        }
        let expected = [
            json!({ "op": operation }),
            json!({ "method": operation, "params": {} }),
        ];
        (!expected.contains(request)).then(|| {
            AdapterRefusal::with_detail(
                "invalid_params",
                "connectors operations take no parameters",
                json!({ "field": "params" }),
            )
            .into_handler_outcome()
        })
    }

    /// Everything the page is told now, without waiting for anything.
    fn connectors(&self) -> ConnectorsReply {
        let access_choices = self.lifecycle.confinement.known_access_choices();
        let configured = self.registry.read().expect("server registry lock").clone();
        let now = (self.tools_clock)();
        let rows: Vec<_> = configured
            .iter()
            .map(|(server, configured)| {
                Row::new(
                    server,
                    &configured.config,
                    self.lifecycle.statuses.get(server),
                    access_choices.as_deref(),
                    configured.capabilities(now, &self.changes),
                )
            })
            .collect();
        ConnectorsReply {
            version: version(&rows, access_choices.as_deref()),
            watch: true,
            rows,
            access_choices,
        }
    }

    pub(super) async fn serve_connectors_watch(
        &self,
        ctx: &RequestCtx,
        request: &Value,
    ) -> HandlerOutcome {
        let mut watch = match self.watch_connectors(ctx.route_handle(), request) {
            Ok(watch) => watch,
            Err(refusal) => return refusal,
        };
        let connection = ctx.module_handle();
        let notices = async {
            loop {
                if ctx.emit(watch.next().await).await.is_err() {
                    return;
                }
            }
        };
        tokio::select! {
            biased;
            () = ctx.cancelled() => {}
            () = self.watching.ended() => {}
            () = connection.closed() => {}
            () = notices => {}
        }
        HandlerOutcome::Streamed
    }

    /// Opens a watch. [`ConnectorsWatch::next`] returns one notice at a time.
    #[doc(hidden)]
    pub fn watch_connectors(
        &self,
        route: RouteHandle,
        request: &Value,
    ) -> Result<ConnectorsWatch<'_>, HandlerOutcome> {
        if !self
            .registry_ready
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(
                AdapterRefusal::with_detail(MODULE_WARMING, SETTINGS_WARMING, json!({}))
                    .into_handler_outcome(),
            );
        }
        if let Some(refusal) = self.connectors_refusal(Some(route), request, CONNECTORS_WATCH) {
            return Err(refusal);
        }
        Ok(ConnectorsWatch {
            handler: self,
            changed: self.changes.subscribe(),
            told: None,
            seq: 0,
        })
    }

    /// Answers one request as the daemon would deliver it on `route`.
    #[doc(hidden)]
    pub async fn route_outcome_on(&self, route: RouteHandle, body: &[u8]) -> HandlerOutcome {
        self.dispatch_route(
            Some(route),
            body,
            tokio_util::sync::CancellationToken::new(),
        )
        .await
    }

    /// Act as if the check of this computer's Access choices had this result.
    #[doc(hidden)]
    pub fn remember_access_choices(&self, choices: Vec<AccessChoice>) {
        self.lifecycle.confinement.remember(choices);
    }

    /// Use a fixed epoch in watch notices.
    #[doc(hidden)]
    pub fn with_watch_epoch(mut self, epoch: &str) -> Self {
        self.watching.epoch = epoch.to_string();
        self
    }
}

/// One open watch. The first notice comes at once, so a reader that lists the
/// rows after it can't miss a change made in between.
#[doc(hidden)]
pub struct ConnectorsWatch<'a> {
    handler: &'a AdapterHandler,
    changed: watch::Receiver<()>,
    /// The version in the last notice.
    told: Option<String>,
    seq: u64,
}

impl ConnectorsWatch<'_> {
    /// Waits until there is something new to read and returns the notice.
    pub async fn next(&mut self) -> Vec<u8> {
        if self.told.is_none() {
            let confinement = &self.handler.lifecycle.confinement;
            if confinement.known_access_choices().is_none() {
                drop(confinement.probe_in_background());
            }
        }
        loop {
            if self.told.is_some() {
                self.changed
                    .changed()
                    .await
                    .expect("the handler outlives its watches");
                tokio::time::sleep(NOTICE_DELAY).await;
            }
            // Marked before looking, so a later change is never taken for seen.
            self.changed.mark_unchanged();
            let version = self.handler.connectors().version;
            if self.told.as_ref() == Some(&version) {
                continue;
            }
            self.seq += 1;
            let notice = serde_json::to_vec(&Notice {
                epoch: &self.handler.watching.epoch,
                kind: "changed",
                seq: self.seq,
                version: &version,
            })
            .expect("watch notice serializes");
            self.told = Some(version);
            return notice;
        }
    }
}

#[derive(Serialize)]
struct Notice<'a> {
    epoch: &'a str,
    kind: &'static str,
    seq: u64,
    version: &'a str,
}

#[derive(Serialize)]
struct ConnectorsReply {
    version: String,
    watch: bool,
    rows: Vec<Row>,
    /// Absent until the first check of this computer has an answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    access_choices: Option<Vec<AccessChoice>>,
}

/// Names the facts themselves, so the same facts have the same version after
/// the adapter restarted.
fn version(rows: &[Row], access_choices: Option<&[AccessChoice]>) -> String {
    let facts = serde_jcs::to_vec(&(rows, access_choices)).expect("connector rows canonicalize");
    format!("{:x}", Sha256::digest(facts))
}

/// One configured server. The command line and the environment must never get
/// in here: they can hold secrets, and nothing on the page needs them.
#[derive(Serialize)]
struct Row {
    id: String,
    kind: &'static str,
    transport: &'static str,
    category: &'static str,
    name: String,
    status: RowStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    can: Option<Capabilities>,
    /// Vault ids, never what they stand for.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    credentials: BTreeSet<String>,
    settings: SettingsLocation,
    access: RowAccess,
}

#[derive(Serialize)]
struct SettingsLocation {
    module: &'static str,
    /// The JSON pointer that settings plans use for this entry.
    path: String,
}

#[derive(Serialize)]
struct RowAccess {
    effective: Access,
    folders: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    working_folder: Option<String>,
}

impl Row {
    fn new(
        server: &str,
        config: &ServerConfig,
        status: ServerStatus,
        access_choices: Option<&[AccessChoice]>,
        can: Option<Capabilities>,
    ) -> Self {
        let text = |path: &Path| path.to_string_lossy().into_owned();
        let first_folder = (config.access != Access::Full)
            .then(|| config.folders.first())
            .flatten();
        Self {
            id: format!("mcp:{server}"),
            kind: "mcp_server",
            transport: "local",
            category: "other",
            name: server.to_string(),
            status: RowStatus::new(config, status, access_choices),
            can,
            credentials: config
                .env
                .values()
                .filter_map(|binding| match binding {
                    EnvironmentValue::CredentialRef(id) => Some(id.clone()),
                    EnvironmentValue::Literal(_) => None,
                })
                .collect(),
            settings: SettingsLocation {
                module: MODULE_ID,
                path: format!("/servers/{server}"),
            },
            access: RowAccess {
                // Always the saved choice. Where it can't be honoured, the server
                // doesn't run at all and its status says so.
                effective: config.access,
                folders: config.folders.iter().map(|folder| text(folder)).collect(),
                // As the settings name it: resolving it would mean reading the
                // disk, which can hang on a network folder.
                working_folder: config
                    .cwd
                    .as_ref()
                    .or(first_folder)
                    .map(|folder| text(folder))
                    .filter(|folder| is_absolute(folder)),
            },
        }
    }
}

/// Whether `folder` is absolute on either kind of system. A relative one would
/// be relative to the adapter, which tells a reader nothing.
fn is_absolute(folder: &str) -> bool {
    let bytes = folder.as_bytes();
    matches!(bytes, [b'/', ..] | [b'\\', b'\\', ..])
        || matches!(bytes, [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic())
}

#[derive(Debug, Serialize, PartialEq, Eq)]
struct RowStatus {
    state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'static str>,
}

impl RowStatus {
    fn new(
        config: &ServerConfig,
        known: ServerStatus,
        access_choices: Option<&[AccessChoice]>,
    ) -> Self {
        let state = |state, reason: Option<SpawnFailureCause>| Self {
            state,
            reason: reason.map(SpawnFailureCause::as_str),
        };
        if config.disabled {
            return state("disabled", None);
        }
        match known {
            ServerStatus::Running => return state("running", None),
            ServerStatus::Starting => return state("starting", None),
            ServerStatus::Idle | ServerStatus::Failed(_) => {}
        }
        let choice = access_choices
            .into_iter()
            .flatten()
            .find(|choice| choice.access == config.access);
        if let Some(cause) = certain_refusal(config, choice) {
            return state("refused", Some(cause));
        }
        match known {
            // The launcher was installed after that start.
            ServerStatus::Failed(SpawnFailureCause::LauncherMissing) if choice.is_some() => {
                state("ready", None)
            }
            ServerStatus::Failed(cause) if cause.is_start_refusal() => {
                state("refused", Some(cause))
            }
            ServerStatus::Failed(cause) => state("failed", Some(cause)),
            _ => state("ready", None),
        }
    }
}

/// Why the next start will be refused, when settings and the known Access
/// choice already settle it. The checks come in the order a start makes them.
fn certain_refusal(
    config: &ServerConfig,
    choice: Option<&AccessChoice>,
) -> Option<SpawnFailureCause> {
    if config.access == Access::Full {
        return None;
    }
    let unavailable = choice.filter(|choice| !choice.available);
    let reason = unavailable.and_then(|choice| choice.reason);
    if reason == Some(AccessReason::WindowsRunsAsYou) {
        return Some(SpawnFailureCause::AccessUnavailable);
    }
    if config.folders.is_empty() && config.cwd.is_some() {
        return Some(SpawnFailureCause::CwdOutsideFolders);
    }
    unavailable.map(|_| match reason {
        Some(AccessReason::LauncherMissing) => SpawnFailureCause::LauncherMissing,
        _ => SpawnFailureCause::AccessUnavailable,
    })
}

#[derive(Debug, Default, Serialize, PartialEq, Eq)]
struct Capabilities {
    reads: usize,
    writes: usize,
    #[serde(rename = "highestRisk", skip_serializing_if = "Option::is_none")]
    highest_risk: Option<&'static str>,
}

impl ConfiguredServer {
    /// Counted from the server's complete cached tools list, and only if every
    /// tool says whether it is read-only.
    fn capabilities(&self, now: Duration, changes: &Changes) -> Option<Capabilities> {
        if !self.config.cache_tools_list {
            return None;
        }
        let cached = self.cached_tools(now, changes);
        let mut seen = HashSet::new();
        let mut cursor = None;
        let mut tools = Vec::new();
        loop {
            let page = &cached.get(&cursor)?.payload;
            tools.extend(page.get("tools")?.as_array()?);
            match page.get("nextCursor") {
                None | Some(Value::Null) => return capabilities_of(&tools),
                Some(next) => {
                    let next = next.to_string();
                    // A server that repeats a cursor has no last page.
                    if !seen.insert(next.clone()) {
                        return None;
                    }
                    cursor = Some(next);
                }
            }
        }
    }
}

fn capabilities_of(tools: &[&Value]) -> Option<Capabilities> {
    let hint = |tool: &Value, name| tool.get("annotations")?.get(name)?.as_bool();
    let mut can = Capabilities::default();
    let mut destructive = Vec::new();
    for tool in tools {
        if hint(tool, "readOnlyHint")? {
            can.reads += 1;
        } else {
            can.writes += 1;
            destructive.push(hint(tool, "destructiveHint"));
        }
    }
    can.highest_risk = if destructive.contains(&Some(true)) {
        Some("destructive")
    } else if destructive.contains(&None) {
        // A writing tool that doesn't say could be either.
        None
    } else if can.writes > 0 {
        Some("write")
    } else {
        (can.reads > 0).then_some("read")
    };
    Some(can)
}

#[cfg(test)]
mod tests;
