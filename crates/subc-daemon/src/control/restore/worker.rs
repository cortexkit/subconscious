use std::{io, path::Path, process::Stdio};

use tokio::{
    io::AsyncWriteExt as _,
    process::{Child, Command},
};

pub(super) struct Worker {
    child: Child,
    #[cfg(windows)]
    job: subc_jobobject::JobObject,
}

impl Worker {
    pub(super) async fn spawn(
        program: &Path,
        connection: &Path,
        run: &str,
    ) -> io::Result<(Self, String)> {
        use std::fmt::Write as _;
        let mut bytes = [0; 32];
        getrandom::getrandom(&mut bytes)
            .map_err(|_| io::Error::other("could not create restore worker secret"))?;
        let mut line = String::with_capacity(65);
        for byte in bytes {
            let _ = write!(line, "{byte:02x}");
        }
        line.push('\n');

        let mut command = Command::new(program);
        command
            .arg("--subc")
            .arg(connection)
            .args(["restore", "--worker", run])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(unix)]
        let mut worker = {
            command.process_group(0);
            Self {
                child: subc_os::child_spawn::tokio_spawn(&mut command)?,
            }
        };
        #[cfg(windows)]
        let mut worker = {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
            subc_jobobject::suspend_on_create_async(&mut command);
            let job = subc_jobobject::JobObject::new()?;
            let child = subc_os::child_spawn::tokio_spawn(&mut command)?;
            let pid = child
                .id()
                .ok_or_else(|| io::Error::other("restore worker has no process id"))?;
            let contained = subc_jobobject::ContainedChild::contain(child, job, pid)?;
            Self {
                child: contained.child,
                job: contained.job,
            }
        };

        let sent = match worker.child.stdin.take() {
            Some(mut stdin) => stdin.write_all(line.as_bytes()).await,
            None => Err(io::Error::other("restore worker has no standard input")),
        };
        if let Err(error) = sent {
            let _ = worker.end_group();
            let _ = worker.wait().await;
            return Err(error);
        }
        line.pop();
        Ok((worker, line))
    }

    pub(super) async fn wait(&mut self) -> io::Result<std::process::ExitStatus> {
        self.child.wait().await
    }

    pub(super) fn end_group(&mut self) -> io::Result<()> {
        // The group belongs to the unreaped child; never signal a remembered PID.
        #[cfg(unix)]
        {
            use rustix::process::{kill_process_group, Pid, Signal};
            let pid = self.child.id().and_then(|id| Pid::from_raw(id as i32));
            if let Some(pid) = pid {
                kill_process_group(pid, Signal::KILL)?;
            }
            Ok(())
        }
        #[cfg(windows)]
        self.job.terminate()
    }
}
