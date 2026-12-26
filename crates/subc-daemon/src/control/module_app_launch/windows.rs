use super::{
    control_error_frame, ConnectionId, ControlHandler, Frame, RouterError, APP_LAUNCH_MODULE,
};
use crate::{
    control::control_response_body_frame,
    daemon_config::{self, StorageConfig},
    supervise::RegistrationSpawn,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    ffi::OsStr,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use subc_os::{
    windows_acl,
    windows_spawn::{
        self,
        pending_app::{self, Birth, Disposition, HeldImage, PendingApp, SweepOutcome},
    },
};
use subc_protocol::session::{
    AppLaunchOutcome, AppLaunchSettled, AppLaunchSuspended, AppLaunchSuspendedReply,
    ModuleControlRequestFromModule,
};
use tokio::time::Instant;
use tracing::{info, warn};

const DEADLINE: Duration = Duration::from_secs(30);
const MAX_PENDING: usize = 32;
const MAX_RECORD_BYTES: u64 = 256 * 1024;

type LaunchError = (&'static str, &'static str);
const UNAVAILABLE: LaunchError = (
    "app_launch_unavailable",
    "the daemon could not prepare or complete the app launch",
);
const NOT_ADMITTED: LaunchError = (
    "app_launch_not_allowed",
    "app launch requires the Browser and Computer Use module's current verified registration",
);
const WITH_ARGUMENTS: LaunchError = (
    "app_arguments_not_allowed",
    "CortexKit opens apps only without arguments",
);
const UNKNOWN_LAUNCH: LaunchError = (
    "unknown_launch",
    "no pending app launch belongs to this registration",
);
const STATE_MISMATCH: LaunchError = (
    "launch_outcome_mismatch",
    "the reported outcome does not match the app's state",
);

pub(crate) struct PendingLaunches {
    dir: PathBuf,
    roots: std::sync::RwLock<Vec<(&'static str, PathBuf)>>,
    live: Mutex<LaunchTable>,
}

#[derive(Default)]
struct LaunchTable {
    closing: bool,
    entries: HashMap<String, Arc<LiveLaunch>>,
}

struct LiveLaunch {
    connection: ConnectionId,
    // Settle and cleanup serialize only for this launch, not for the table.
    pending: Mutex<Option<Pending>>,
}

struct Pending {
    app: PendingApp,
    record: Record,
}

#[derive(Serialize, Deserialize)]
struct Record {
    launch_id: String,
    pid: u32,
    creation_time: u64,
    thread_id: u32,
    thread_creation_time: u64,
    image: PathBuf,
    requester: String,
    /// Connection owning the channel-0 registration request.
    route: u64,
}

impl Record {
    fn birth(&self) -> Birth {
        Birth {
            pid: self.pid,
            creation_time: self.creation_time,
            thread_id: self.thread_id,
            thread_creation_time: self.thread_creation_time,
        }
    }

    fn log(&self, outcome: &str, reason: &str) {
        info!(pid = self.pid, creation_time = self.creation_time, image = %self.image.display(),
            requester = %self.requester, route = self.route, channel = 0, launch_id = %self.launch_id,
            outcome, reason, "module app launch");
    }
}

/// Where the module that asks for launches keeps its data.
fn module_data(storage: Option<&StorageConfig>, data: &Path) -> PathBuf {
    match storage {
        Some(StorageConfig::Sqlite { data_home }) => {
            data_home.join("cortexkit").join(APP_LAUNCH_MODULE)
        }
        None => data.join(APP_LAUNCH_MODULE),
    }
}

impl PendingLaunches {
    /// The service learnt only after its start where modules keep their data.
    pub(crate) fn protect_module_data(&self, storage: Option<&StorageConfig>) {
        let data = daemon_config::default_data_home().join("cortexkit");
        self.roots
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(("requesting module data folder", module_data(storage, &data)));
    }

    pub(crate) fn at_startup(
        storage: Option<&StorageConfig>,
        config: Option<&Path>,
    ) -> io::Result<Self> {
        let run = daemon_config::daemon_run_dir().map_err(io::Error::other)?;
        let data = daemon_config::default_data_home().join("cortexkit");
        let config_home = daemon_config::default_config_home().join("cortexkit");
        let module_data = module_data(storage, &data);
        let mut roots = vec![
            ("user temp folder", std::env::temp_dir()),
            ("CortexKit staging folder", data.join("staging")),
            ("requesting module data folder", module_data),
            ("CortexKit data folder", data),
            ("CortexKit config folder", config_home),
        ];
        if let Some(stage) = std::env::var_os("CK_STAGING").filter(|p| !p.is_empty()) {
            roots.insert(1, ("CortexKit staging folder", PathBuf::from(stage)));
        }
        if let Some(config_dir) = config
            .and_then(Path::parent)
            .filter(|path| path.is_absolute())
        {
            roots.push(("CortexKit config folder", config_dir.to_owned()));
        }
        Self::open(run.join("pending-app-launches"), roots)
    }

    fn open(dir: PathBuf, roots: Vec<(&'static str, PathBuf)>) -> io::Result<Self> {
        windows_acl::create_missing_private_dirs(&dir)?;
        windows_acl::verify_private_dir(&dir)?;
        let manager = Self {
            dir,
            roots: std::sync::RwLock::new(roots),
            live: Mutex::default(),
        };
        manager.sweep()?;
        Ok(manager)
    }

    /// Refuse an image if any of its names lies in a refused folder. Programs
    /// that come with Windows normally have a second name below `WinSxS`, so
    /// several names alone are no reason to refuse.
    fn check_floor(&self, image: &HeldImage) -> Result<(), LaunchError> {
        let names = image.names().map_err(|error| {
            warn!(%error, "could not read every name of an app launch image");
            (
                "image_not_allowed",
                "could not verify every name of the app image",
            )
        })?;
        for (rule, root) in &*self
            .roots
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
        {
            if names.any_beneath(root).map_err(|error| {
                warn!(%error, rule, "could not resolve an app launch floor rule");
                (
                    "image_not_allowed",
                    "could not verify the app launch containment floor",
                )
            })? {
                return Err(("image_not_allowed", rule));
            }
        }
        Ok(())
    }

    fn launch(
        self: &Arc<Self>,
        request: AppLaunchSuspended,
        connection: ConnectionId,
        caller: &RegistrationSpawn,
        still_registered: impl Fn() -> bool,
    ) -> Result<AppLaunchSuspendedReply, LaunchError> {
        // The module never sends any by itself. With arguments, a harmless app such
        // as a browser or an editor could be made to do something else.
        if !request.arguments.is_empty() {
            return Err(WITH_ARGUMENTS);
        }
        // `check_floor` looks at all names, so an image may have several.
        let image = HeldImage::open_with_any_names(Path::new(&request.image)).map_err(|error| {
            warn!(%error, "could not open app launch image");
            (
                "image_not_allowed",
                "could not open and retain the image for containment checks",
            )
        })?;
        self.check_floor(&image)?;
        let environment = windows_spawn::system_locations()
            .and_then(|system| {
                crate::app_open::windows_app_environment(std::env::vars_os(), &system, &[])
            })
            .map_err(launch_failure)?;
        let mut random = [0; 16];
        getrandom::getrandom(&mut random).map_err(|_| UNAVAILABLE)?;
        let launch_id = format!("{:032x}", u128::from_be_bytes(random));
        let target = caller.app_launch_caller.get().ok_or(NOT_ADMITTED)?;
        {
            let live = self.live.lock().unwrap_or_else(|error| error.into_inner());
            if live.closing {
                return Err(UNAVAILABLE);
            }
            if live.entries.len() >= MAX_PENDING {
                return Err(("app_launch_busy", "too many unsettled app launches"));
            }
        }
        if !caller.launch_ready() || !still_registered() {
            return Err(NOT_ADMITTED);
        }
        // The job is assigned atomically at creation. Any failure before
        // publication, including losing the requester, drops the app and job.
        let deadline = Instant::now() + DEADLINE;
        let app = PendingApp::create(
            &image,
            std::iter::empty(),
            &environment,
            Path::new(&request.working_directory),
        )
        .map_err(|error| {
            let detail = if error.kind() == io::ErrorKind::InvalidData {
                "the held image could not be matched to the mapped image"
            } else {
                "could not create the suspended app"
            };
            warn!(%error, "Windows app creation refused");
            (UNAVAILABLE.0, detail)
        })?;
        // Holding the file doesn't stop anyone from giving it another name, and
        // that name can lie in a refused folder.
        self.check_floor(&image)?;
        let birth = app.birth();
        let record = Record {
            launch_id: launch_id.clone(),
            pid: birth.pid,
            creation_time: birth.creation_time,
            thread_id: birth.thread_id,
            thread_creation_time: birth.thread_creation_time,
            image: image.path().to_owned(),
            requester: APP_LAUNCH_MODULE.to_owned(),
            route: connection.get(),
        };
        self.write(&record).map_err(launch_failure)?;
        // Disconnect removes the registration before taking this same lock.
        // Either it observes the inserted launch, or the recheck refuses it.
        let mut live = self.live.lock().unwrap_or_else(|error| error.into_inner());
        let handles = if live.closing {
            Err(UNAVAILABLE)
        } else if live.entries.len() >= MAX_PENDING {
            Err(("app_launch_busy", "too many unsettled app launches"))
        } else if Instant::now() >= deadline {
            Err((
                "app_launch_timeout",
                "the app launch deadline elapsed before delivery",
            ))
        } else if !caller.launch_ready() || !still_registered() {
            Err(NOT_ADMITTED)
        } else {
            app.duplicate_to(target).map_err(launch_failure)
        };
        let (process_handle, thread_handle) = match handles {
            Ok(handles) => handles,
            Err(error) => {
                drop(live);
                record.log("aborted", "before_delivery");
                self.remove(&self.path(&launch_id));
                return Err(error);
            }
        };
        record.log("suspended", "created");
        live.entries.insert(
            launch_id.clone(),
            Arc::new(LiveLaunch {
                connection,
                pending: Mutex::new(Some(Pending { app, record })),
            }),
        );
        self.schedule_deadline(connection, launch_id.clone(), deadline);
        Ok(AppLaunchSuspendedReply {
            launch_id,
            pid: birth.pid,
            creation_time: birth.creation_time,
            process_handle,
            thread_handle,
        })
    }

    fn schedule_deadline(
        self: &Arc<Self>,
        connection: ConnectionId,
        id: String,
        deadline: Instant,
    ) -> tokio::task::JoinHandle<()> {
        let manager = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep_until(deadline).await;
            let _ = tokio::task::spawn_blocking(move || {
                manager.cleanup(connection, Some(&id), "deadline")
            })
            .await;
        })
    }

    fn settle(
        &self,
        connection: ConnectionId,
        request: AppLaunchSettled,
    ) -> Result<(), LaunchError> {
        let entry = self
            .live
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entries
            .get(&request.launch_id)
            .filter(|entry| entry.connection == connection)
            .cloned()
            .ok_or(UNKNOWN_LAUNCH)?;
        let mut slot = entry
            .pending
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let pending = slot.as_mut().ok_or(UNKNOWN_LAUNCH)?;
        let actual = pending
            .app
            .settle(request.outcome == AppLaunchOutcome::Resumed)
            .map_err(launch_failure)?;
        let Some(actual) = actual else {
            return Err(STATE_MISMATCH);
        };
        let pending = slot.take().expect("settled launch is still in its slot");
        // A short-lived app can exit after the requester resumes it but before
        // this request arrives. The daemon did not terminate it in this branch.
        let exited_after_reported_resume =
            request.outcome == AppLaunchOutcome::Resumed && actual == Disposition::Terminated;
        if exited_after_reported_resume {
            pending
                .record
                .log("exited", "settled_after_reported_resume");
        } else {
            pending
                .record
                .log(disposition_label(Some(actual)), "settled");
        }
        self.finish(pending);
        match (request.outcome, actual) {
            (AppLaunchOutcome::Terminated, Disposition::Resumed) => Err(STATE_MISMATCH),
            _ => Ok(()),
        }
    }

    fn cleanup(&self, connection: ConnectionId, id: Option<&str>, reason: &str) {
        let entries = self.for_connection(connection, id);
        self.cleanup_entries(entries, reason);
    }

    fn for_connection(&self, connection: ConnectionId, id: Option<&str>) -> Vec<Arc<LiveLaunch>> {
        self.live
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entries
            .iter()
            .filter(|(key, entry)| entry.connection == connection && id.is_none_or(|id| id == *key))
            .map(|(_, entry)| Arc::clone(entry))
            .collect()
    }

    fn cleanup_entries(&self, entries: Vec<Arc<LiveLaunch>>, reason: &str) {
        for entry in entries {
            let mut slot = entry
                .pending
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let Some(mut pending) = slot.take() else {
                continue;
            };
            match pending.app.settle(false) {
                Ok(actual) => pending.record.log(disposition_label(actual), reason),
                Err(error) => {
                    // Fail closed: the job still has kill-on-close and owns the
                    // only kernel state that can safely contain this app.
                    warn!(%error, launch_id = pending.record.launch_id, "app state unavailable during cleanup");
                    pending.record.log("containment_closed", reason);
                }
            }
            self.finish(pending);
        }
    }

    fn finish(&self, pending: Pending) {
        let Pending { app, record } = pending;
        // Keep the entry visible until cleanup and job close are complete.
        // Shutdown can then wait for a concurrent settle or disconnect by
        // taking that entry's own lock, without holding the table lock.
        drop(app);
        self.remove(&self.path(&record.launch_id));
        self.live
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entries
            .remove(&record.launch_id);
    }

    pub(crate) fn shutdown(&self) {
        let entries = {
            let mut live = self.live.lock().unwrap_or_else(|error| error.into_inner());
            live.closing = true;
            live.entries.values().cloned().collect()
        };
        self.cleanup_entries(entries, "graceful_shutdown");
    }

    fn write(&self, record: &Record) -> io::Result<()> {
        let bytes = serde_json::to_vec(record)?;
        let temp = self.dir.join(format!("{}.tmp", record.launch_id));
        let result = (|| {
            let mut file = windows_acl::create_private_file(&temp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            subc_os::durable_replace(&temp, &self.path(&record.launch_id)).map_err(io::Error::other)
        })();
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result
    }

    fn path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    fn remove(&self, path: &Path) {
        if let Err(error) = fs::remove_file(path) {
            if error.kind() != io::ErrorKind::NotFound {
                warn!(%error, "could not remove pending app launch record");
            }
        }
    }

    fn sweep(&self) -> io::Result<()> {
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            let path = entry.path();
            if !entry.file_type()?.is_file()
                || !path
                    .file_stem()
                    .and_then(OsStr::to_str)
                    .is_some_and(valid_id)
            {
                continue;
            }
            match path.extension().and_then(OsStr::to_str) {
                Some("json") => {
                    self.sweep_record(&path);
                }
                Some("tmp") => self.remove(&path),
                _ => {}
            }
        }
        Ok(())
    }

    fn sweep_record(&self, path: &Path) {
        let record = match read_record(path) {
            Ok(record) => record,
            Err(error) => {
                warn!(%error, "could not read pending app launch record");
                return;
            }
        };
        let outcome = match pending_app::sweep(record.birth()) {
            Ok(SweepOutcome::NoMatchingProcess) => "no_matching_process",
            Ok(SweepOutcome::NoMatchingThread) => {
                warn!(pid = record.pid, creation_time = record.creation_time,
                    image = %record.image.display(), launch_id = %record.launch_id,
                    "pending app survived daemon exit but its original primary thread is gone; app was not ended");
                return;
            }
            Ok(SweepOutcome::Settled(actual)) => disposition_label(Some(actual)),
            Ok(SweepOutcome::Blocked(error)) => {
                warn!(%error, pid = record.pid, creation_time = record.creation_time,
                    image = %record.image.display(), launch_id = %record.launch_id,
                    "pending app survived daemon exit and could not be ended");
                // Keep the record as evidence until a later sweep can resolve it.
                return;
            }
            Err(error) => {
                warn!(%error, pid = record.pid, creation_time = record.creation_time,
                    image = %record.image.display(), launch_id = %record.launch_id,
                    "could not verify whether a pending app survived daemon exit");
                return;
            }
        };
        record.log(outcome, "startup_sweep");
        self.remove(path);
    }
}

fn read_record(path: &Path) -> io::Result<Record> {
    let file = File::open(path)?;
    windows_acl::verify_owner_only(&file)?;
    let record: Record = serde_json::from_reader(file.take(MAX_RECORD_BYTES))?;
    if record.requester != APP_LAUNCH_MODULE
        || !valid_id(&record.launch_id)
        || path.file_stem().and_then(OsStr::to_str) != Some(record.launch_id.as_str())
    {
        return Err(io::Error::other("invalid pending launch record"));
    }
    Ok(record)
}

fn disposition_label(disposition: Option<Disposition>) -> &'static str {
    match disposition {
        Some(Disposition::Resumed) => "resumed",
        Some(Disposition::Terminated) => "terminated",
        None => "no_matching_process",
    }
}

fn valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn launch_failure(error: io::Error) -> LaunchError {
    warn!(%error, "Windows app launch could not be completed");
    UNAVAILABLE
}

impl ControlHandler {
    pub(in crate::control) fn advertise_module_app_launch(&self, connection: ConnectionId) -> bool {
        self.config_runtime
            .as_ref()
            .is_none_or(|owner| !owner.refuses_control_in_recovery())
            && self.pending_app_launches.as_ref().is_some_and(|manager| {
                !manager
                    .live
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .closing
            })
            && self.app_launch_registration(connection).is_some()
    }

    fn app_launch_registration(&self, connection: ConnectionId) -> Option<Arc<RegistrationSpawn>> {
        let registration = self.registry.get_module(APP_LAUNCH_MODULE).ok()??;
        if registration.connection_id != connection {
            return None;
        }
        let current_nonce = self.supervisor.spawn_launch_nonce_for(APP_LAUNCH_MODULE);
        if !matches!(
            self.connection_is_current_launch(
                APP_LAUNCH_MODULE,
                connection,
                current_nonce.as_deref()
            ),
            crate::scopes::LaunchStanding::Current
        ) {
            return None;
        }
        // A supervised registration channel proves its own spawn. A nonce
        // registration must also be opened by the exact process that will
        // receive the handles, not just another process with the same nonce.
        let spawn = match self.supervisor.registration_spawn(connection) {
            Some(spawn) => spawn,
            None => {
                let nonce = current_nonce?;
                let spawn = self
                    .supervisor
                    .nonce_hello_spawn(APP_LAUNCH_MODULE, &nonce)?;
                let caller = spawn.app_launch_caller.get()?;
                if self.captured_windows_peer_birth(connection)
                    != Some((caller.process().pid(), caller.start_time()))
                {
                    return None;
                }
                spawn
            }
        };
        (spawn.module_id == APP_LAUNCH_MODULE
            && spawn.launch_ready()
            && spawn.app_launch_caller.get().is_some())
        .then_some(spawn)
    }

    pub(in crate::control) async fn windows_module_app_launch(
        &self,
        connection: ConnectionId,
        frame: Frame,
    ) -> Result<Vec<Frame>, RouterError> {
        let refuse = |code, message| {
            self.audit_app_launch_refusal(connection, &frame, code, message);
            control_error_frame(&frame, code, message)
        };
        let Some(spawn) = self.app_launch_registration(connection) else {
            return Ok(vec![refuse(NOT_ADMITTED.0, NOT_ADMITTED.1)?]);
        };
        let Some(manager) = self.pending_app_launches.clone() else {
            return Ok(vec![refuse(UNAVAILABLE.0, UNAVAILABLE.1)?]);
        };
        let Ok(request) = serde_json::from_slice::<ModuleControlRequestFromModule>(&frame.body)
        else {
            // Deserializer diagnostics can contain the malformed input itself.
            return Ok(vec![refuse(
                "invalid_control_body",
                "malformed app launch control body",
            )?]);
        };
        let handler = self.clone();
        let result = tokio::task::spawn_blocking(move || match request {
            ModuleControlRequestFromModule::AppLaunchSuspended(request) => manager
                .launch(request, connection, &spawn, || {
                    handler
                        .app_launch_registration(connection)
                        .is_some_and(|current| Arc::ptr_eq(&spawn, &current))
                })
                .map(Some),
            ModuleControlRequestFromModule::AppLaunchSettled(request) => {
                manager.settle(connection, request).map(|()| None)
            }
            _ => Err(("invalid_control_body", "not an app launch control body")),
        })
        .await
        .unwrap_or(Err(UNAVAILABLE));
        let reply = match result {
            Ok(Some(reply)) => {
                control_response_body_frame(&frame, &reply, "AppLaunchSuspendedReply")?
            }
            Ok(None) => control_response_body_frame(
                &frame,
                &serde_json::json!({}),
                "AppLaunchSettledReply",
            )?,
            Err((code, message)) => refuse(code, message)?,
        };
        Ok(vec![reply])
    }

    pub(in crate::control) fn module_app_launch_disconnected(&self, connection: ConnectionId) {
        if let Some(manager) = self.pending_app_launches.clone() {
            let entries = manager.for_connection(connection, None);
            if !entries.is_empty() {
                tokio::task::spawn_blocking(move || {
                    manager.cleanup_entries(entries, "disconnected")
                });
            }
        }
    }
}

#[cfg(test)]
mod tests;
