//! One child's process and everything it starts.

use std::{collections::BTreeMap, ffi::OsString, path::Path};

use tokio::process::{Child, Command};

/// Every process a child started. Dropping it ends them all.
pub(crate) struct ProcessTree {
    #[cfg(unix)]
    group: rustix::process::Pid,
    #[cfg(windows)]
    job: subc_jobobject::JobObject,
}

impl ProcessTree {
    /// The process group a child was started to lead.
    #[cfg(unix)]
    pub(crate) fn led_by(child: &Child) -> Self {
        Self {
            group: rustix::process::Pid::from_raw(child.id().expect("new child has a pid") as i32)
                .expect("child pid is positive"),
        }
    }

    pub(crate) fn terminate(&self) {
        #[cfg(unix)]
        let _ = rustix::process::kill_process_group(self.group, rustix::process::Signal::KILL);
        #[cfg(windows)]
        let _ = self.job.terminate();
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        self.terminate();
    }
}

/// What every server gets, however it is started.
pub(super) fn set_child_surroundings(
    command: &mut Command,
    environment: BTreeMap<OsString, OsString>,
    working_folder: Option<&Path>,
) {
    command
        .env_clear()
        .envs(environment)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    if let Some(folder) = working_folder {
        command.current_dir(folder);
    }
}

#[cfg(unix)]
pub(super) async fn spawn_contained(
    command: &mut Command,
) -> std::io::Result<(Child, ProcessTree)> {
    command.process_group(0);
    // Takes the lock that confined starts hold while their descriptors can be
    // inherited, so this child never receives them.
    let child = subc_os::child_spawn::tokio_spawn(command)?;
    let tree = ProcessTree::led_by(&child);
    Ok((child, tree))
}

#[cfg(windows)]
pub(super) async fn spawn_contained(
    command: &mut Command,
) -> std::io::Result<(Child, ProcessTree)> {
    let job = subc_jobobject::JobObject::new()?;
    subc_jobobject::suspend_on_create_async(command);
    let mut child = command.spawn()?;
    let contained = job.assign(&child).and_then(|()| {
        subc_jobobject::resume_main_thread(child.id().expect("new child has a pid"))
    });
    if let Err(error) = contained {
        let _ = job.terminate();
        let _ = child.start_kill();
        let _ = child.wait().await;
        return Err(error);
    }
    Ok((child, ProcessTree { job }))
}
