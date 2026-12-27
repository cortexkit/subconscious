//! `ck machine show` and `ck machine adopt`: the id under which every module
//! knows this installation.

use std::path::{Path, PathBuf};

use serde_json::json;
use subc_control::{machine::MachineStatusReply, ClientControlRequest};
use subc_core::machine::Held;
use subc_daemon::machine_id::{self, AdoptError, MachineId};

use super::{
    super::{discover_connection_file, CkClient, CkError, JsonOutput},
    decide::Service as _,
    problem::{held_refusal, Problem},
    running::Running,
    view,
};

const COPIED_INSTEAD: &str =
    "If this CortexKit was copied from another computer, start it and run ck machine instead.";

/// What `ck machine` learned about the daemon.
enum RunningDaemon {
    /// No daemon answered: no connection file, or nothing authenticated at it.
    NotRunning,
    Running {
        pid: u32,
        /// `None` when the daemon predates the machine id or `server.describe`
        /// did not answer.
        machine_id: Option<String>,
        /// `None` when the daemon predates the question.
        status: Option<Result<MachineStatusReply, Problem>>,
    },
}

async fn probe_running_daemon(subc: Option<&Path>) -> RunningDaemon {
    let Ok(resolved) = discover_connection_file(subc) else {
        return RunningDaemon::NotRunning;
    };
    let Ok(mut client) = CkClient::connect(resolved).await else {
        return RunningDaemon::NotRunning;
    };
    let machine_id = client
        .rpc_value(ClientControlRequest::ServerDescribe {})
        .await
        .ok()
        .and_then(|describe| describe.get("machine_id")?.as_str().map(str::to_owned));
    let status = match Running::reach(subc).await {
        Ok(mut service) => service.status().await,
        Err(problem) => Err(problem),
    };
    RunningDaemon::Running {
        pid: client.info.pid,
        machine_id,
        status: match status {
            Err(problem) if problem.is_older_service() => None,
            status => Some(status),
        },
    }
}

fn machine_id_path_or_error() -> Result<PathBuf, CkError> {
    machine_id::default_machine_id_path().map_err(|error| CkError::Message(error.to_string()))
}

pub(super) async fn show(subc: Option<&Path>, json_output: JsonOutput) -> Result<(), CkError> {
    let path = machine_id_path_or_error()?;
    let stored = machine_id::read(&path);
    let daemon = probe_running_daemon(subc).await;
    let stored_id = stored.as_ref().ok().and_then(|id| id.as_ref());
    let served_id = match &daemon {
        RunningDaemon::Running { machine_id, .. } => machine_id.as_deref(),
        RunningDaemon::NotRunning => None,
    };
    let status = match &daemon {
        RunningDaemon::Running { status, .. } => status.as_ref(),
        RunningDaemon::NotRunning => None,
    };
    let differ = match (stored_id, served_id) {
        (Some(stored), Some(served)) => stored.as_str() != served,
        _ => false,
    };

    if json_output.enabled {
        let file = match &stored {
            Ok(id) => json!({
                "path": path.display().to_string(),
                "machine_id": id.as_ref().map(|id| id.as_str()),
            }),
            Err(error) => json!({
                "path": path.display().to_string(),
                "machine_id": null,
                "error": error.to_string(),
            }),
        };
        let daemon = match &daemon {
            RunningDaemon::NotRunning => json!({ "running": false }),
            RunningDaemon::Running {
                pid, machine_id, ..
            } => json!({
                "running": true,
                "pid": pid,
                "machine_id": machine_id,
            }),
        };
        let mut shown = json!({ "file": file, "daemon": daemon, "differ": differ });
        match status {
            Some(Ok(status)) => shown["status"] = serde_json::to_value(status)?,
            Some(Err(problem)) => shown["status_error"] = problem.fields(),
            None => {}
        }
        return json_output.print(&shown);
    }

    match &stored {
        Ok(Some(id)) => println!("file:     {id} ({})", path.display()),
        Ok(None) => println!(
            "file:     absent ({}); the service mints one at its next start",
            path.display()
        ),
        Err(error) => println!("file:     unusable: {error}"),
    }
    match &daemon {
        RunningDaemon::NotRunning => println!("service:  not running"),
        RunningDaemon::Running {
            pid,
            machine_id: Some(id),
            ..
        } => println!("service:  {id} (pid {pid})"),
        RunningDaemon::Running {
            pid,
            machine_id: None,
            ..
        } => println!(
            "service:  running (pid {pid}) but reports no machine id; it predates the machine id"
        ),
    }
    match status {
        Some(Ok(status)) => println!("{}", view::state_line(status)),
        Some(Err(problem)) => println!("state:    couldn't be read: {}", problem.sentence),
        None => {}
    }
    if differ {
        println!(
            "they differ: modules see the service's id until the service restarts, then the file's"
        );
    }
    Ok(())
}

pub(super) async fn adopt(
    subc: Option<&Path>,
    id: &str,
    force: bool,
    json_output: JsonOutput,
) -> Result<(), CkError> {
    let id = MachineId::parse(id)
        .map_err(|error| CkError::Usage(format!("'{id}' is not a machine id: {error}")))?;
    let path = machine_id_path_or_error()?;
    let daemon = probe_running_daemon(subc).await;
    if let RunningDaemon::Running {
        status: Some(Ok(status)),
        ..
    } = &daemon
    {
        // Another id would end the hold without the question that it is there for.
        if let Some(held) = Held::from_state(&status.state) {
            return Err(held_refusal(held));
        }
    }
    if let (RunningDaemon::Running { pid, .. }, false) = (&daemon, force) {
        return Err(CkError::Message(format!(
            "the service is running (pid {pid}); stop it, then run `ck machine adopt {id}` again. \
             --force writes the file now, but the running service keeps serving its current id \
             until it restarts"
        )));
    }
    // The previous value is reported, never required: adopting over a corrupt
    // file is exactly how an operator repairs one.
    let previous = machine_id::read(&path);
    let running = matches!(&daemon, RunningDaemon::Running { .. });
    machine_id::adopt(&path, &id, running).map_err(adopt_error)?;

    if json_output.enabled {
        let (daemon_running, daemon_serves) = match &daemon {
            RunningDaemon::NotRunning => (false, None),
            RunningDaemon::Running { machine_id, .. } => (true, machine_id.clone()),
        };
        return json_output.print(&json!({
            "path": path.display().to_string(),
            "machine_id": id.as_str(),
            "previous": previous.as_ref().ok().and_then(|id| id.as_ref()).map(|id| id.as_str()),
            "takes_effect": "next_daemon_start",
            "daemon_running": daemon_running,
            "daemon_serves": daemon_serves,
            "note": COPIED_INSTEAD,
        }));
    }

    println!("wrote machine id {id} to {}", path.display());
    match &previous {
        Ok(Some(old)) if *old == id => println!("the file already held this id"),
        Ok(Some(old)) => println!("it replaces {old}"),
        Ok(None) => println!("there was no machine id file before"),
        Err(error) => println!("it replaces an unusable file: {error}"),
    }
    println!(
        "This takes effect at the next service start. From then on every module on this machine reports {id}."
    );
    println!("{COPIED_INSTEAD}");
    if let RunningDaemon::Running {
        pid, machine_id, ..
    } = &daemon
    {
        match machine_id {
            Some(current) => println!(
                "The running service (pid {pid}) keeps serving {current} until it restarts."
            ),
            None => println!("The running service (pid {pid}) is unchanged until it restarts."),
        }
    }
    Ok(())
}

fn adopt_error(error: AdoptError) -> CkError {
    CkError::Message(match error {
        AdoptError::Held(state) => {
            if let Some(held) = Held::from_state(&state) {
                return held_refusal(held);
            }
            return CkError::Message(subc_core::machine::UNKNOWN_COMPUTER.into());
        }
        AdoptError::Unknown(_) => subc_core::machine::UNKNOWN_COMPUTER.into(),
        AdoptError::Lock(_) => "Couldn't make sure CortexKit was stopped. Nothing was changed.".into(),
        AdoptError::Remove(_) => "Couldn't prepare to change this computer's id.".into(),
        AdoptError::Write(error) => error.to_string(),
        AdoptError::Remember(_) => "The id was written, but CortexKit couldn't remember this computer. It will try again when it starts.".into(),
    })
}
