use std::{
    collections::HashSet,
    sync::{Arc, Mutex, OnceLock, Weak},
    time::Duration,
};

use tokio::time::{sleep, sleep_until, Instant};

use crate::{
    child_roster::DaemonShutdownFlag, control::control_flags, registry::ConnectionId,
    router::FrameSink,
};

use super::{AppOpenRefusal, ControlHandler, Frame, LiveLaunch, RouteCtx};

const WAIT_LIMIT: Duration = Duration::from_secs(20);
const CHECK_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Default)]
pub(crate) struct AfterExitOpens {
    handler: OnceLock<Weak<ControlHandler>>,
    waiting: Arc<Mutex<HashSet<String>>>,
    #[cfg(test)]
    pub(super) test_limit: Option<Duration>,
    #[cfg(test)]
    pub(super) test_events: Option<tokio::sync::mpsc::UnboundedSender<&'static str>>,
}

impl Clone for AfterExitOpens {
    fn clone(&self) -> Self {
        Self {
            // A router attaches the handler it serves, not the handler it was copied from.
            handler: OnceLock::new(),
            waiting: Arc::clone(&self.waiting),
            #[cfg(test)]
            test_limit: self.test_limit,
            #[cfg(test)]
            test_events: self.test_events.clone(),
        }
    }
}

impl AfterExitOpens {
    pub(crate) fn attach(&self, handler: &Arc<ControlHandler>) {
        self.handler.get_or_init(|| Arc::downgrade(handler));
    }
}

struct AppWait {
    waiting: Arc<Mutex<HashSet<String>>>,
    app: String,
}

impl Drop for AppWait {
    fn drop(&mut self) {
        self.waiting
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.app);
    }
}

impl ControlHandler {
    pub(super) async fn defer_app_open(
        &self,
        app: &str,
        pid: u32,
        connection: ConnectionId,
    ) -> bool {
        let Some(handler) = self.app_open_after_exit.handler.get().cloned() else {
            return false;
        };
        let Some(launch) = self
            .launch_table
            .live_entry(app)
            .filter(|launch| launch.pid == pid)
        else {
            return false;
        };
        #[cfg(any(windows, target_os = "linux"))]
        let captured = self.captured_app_open_caller_matches(connection, app, launch);
        #[cfg(not(any(windows, target_os = "linux")))]
        let captured = None;
        let caller_matches = match captured {
            Some(matches) => matches,
            None => self.resolve_caller(connection).await.pid() == Some(pid),
        };
        if !caller_matches || self.launch_table.live_entry(app) != Some(launch) {
            return false;
        }

        let waiting = &self.app_open_after_exit.waiting;
        if !waiting
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(app.into())
        {
            return true;
        }
        let wait = AppWait {
            waiting: Arc::clone(waiting),
            app: app.into(),
        };
        let flag = self.daemon_shutdown.clone();
        let limit = WAIT_LIMIT;
        #[cfg(test)]
        let limit = self.app_open_after_exit.test_limit.unwrap_or(limit);
        let deadline = Instant::now() + limit;
        #[cfg(test)]
        let events = self.app_open_after_exit.test_events.clone();
        tokio::spawn(async move {
            #[cfg(test)]
            if let Some(events) = &events {
                let _ = events.send("started");
            }
            let app = wait.app.clone();
            let ended = wait_for_exit(&handler, &flag, &app, launch, deadline).await;
            // Once the old process has gone there is no wait to coalesce. The
            // ordinary launch lock serializes the open with any other caller.
            drop(wait);
            let (status, code, new_pid) = match ended {
                Exit::Ended => match open_again(&handler, &flag, &app).await {
                    Ok(reply) => {
                        let status = match reply.status {
                            subc_control::AppOpenStatus::Launched => "launched",
                            _ => "already_running",
                        };
                        (status, String::new(), Some(reply.pid))
                    }
                    Err(error) => ("refused", error.code, None),
                },
                Exit::TimedOut => ("still_running", String::new(), None),
                Exit::Shutdown => ("refused", AppOpenRefusal::shutdown().code.into(), None),
            };
            tracing::info!(
                %app, status, code, pid = new_pid, previous_pid = pid,
                wait_limit_ms = limit.as_millis() as u64,
                "app.open after_exit answered"
            );
            #[cfg(test)]
            if let Some(events) = &events {
                let _ = events.send(status);
            }
        });
        true
    }
}

enum Exit {
    Ended,
    TimedOut,
    Shutdown,
}

async fn wait_for_exit(
    handler: &Weak<ControlHandler>,
    flag: &DaemonShutdownFlag,
    app: &str,
    launch: LiveLaunch,
    deadline: Instant,
) -> Exit {
    loop {
        {
            let Some(control) = handler.upgrade().filter(|_| !flag.is_set()) else {
                return Exit::Shutdown;
            };
            if Instant::now() >= deadline {
                return Exit::TimedOut;
            }
            if control
                .launch_table
                .live_entry(app)
                .is_none_or(|live| live.incarnation != launch.incarnation)
            {
                return Exit::Ended;
            }
        }
        sleep_until(deadline.min(Instant::now() + CHECK_INTERVAL)).await;
    }
}

async fn open_again(
    handler: &Weak<ControlHandler>,
    flag: &DaemonShutdownFlag,
    app: &str,
) -> Result<subc_control::AppOpenReply, subc_protocol::ErrorBody> {
    let control = handler.upgrade().ok_or_else(AppOpenRefusal::shutdown)?;
    // Local approval can come from the service itself. Connection zero is
    // never allocated to an app, so closing the old connection cannot withdraw
    // this question. The frame supplies bookkeeping only; no reply is sent.
    let (sender, _receiver) = tokio::sync::mpsc::channel(1);
    let ctx = RouteCtx {
        connection_id: ConnectionId::new(0),
        egress: FrameSink::new(sender),
    };
    let frame = Frame::build(
        subc_protocol::FrameType::Request,
        control_flags(),
        0,
        0,
        1,
        Vec::new(),
    )
    .expect("a local app.open approval frame is valid");
    tokio::select! {
        biased;
        _ = async { while !flag.is_set() { sleep(CHECK_INTERVAL).await; } } => Err(AppOpenRefusal::shutdown().into()),
        result = control.open_app(&ctx, &frame, app, true, |_| std::future::ready(false)) => result,
    }
}
