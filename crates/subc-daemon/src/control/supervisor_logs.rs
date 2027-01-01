use super::*;
use crate::{
    log_reader::{supervisor as logs, LogDirs, LogError, SERVICE_LOG_ID},
    supervise::{SupervisedModule, SupervisorHandle},
    FrameSink,
};
use subc_control::{SupervisorLogOptions, SupervisorLogPush};

const MAX_LOG_WATCHES: usize = 24;
const LOG_POLL_INTERVAL: Duration = Duration::from_millis(250);

// Keep a slow filesystem or a large history from consuming the daemon's
// blocking pool. A scan that outlives cancellation still holds its permit.
static LOG_IO: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

async fn log_io<T: Send + 'static, E: From<LogError> + Send + 'static>(
    work: impl FnOnce() -> Result<T, E> + Send + 'static,
) -> Result<T, E> {
    let permit = LOG_IO
        .acquire()
        .await
        .expect("log I/O budget is never closed");
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
    .await
    .map_err(|error| LogError(error.to_string()))?
}

impl ControlHandler {
    pub(crate) fn with_service_log(
        mut self,
        run_dir: &std::path::Path,
        incarnation: String,
    ) -> Self {
        self.service_log = Some(ServiceLog {
            dirs: LogDirs::for_service(run_dir),
            incarnation,
        });
        self
    }

    fn log_target(&self, module_id: &str) -> Option<LogTarget> {
        if module_id == SERVICE_LOG_ID {
            self.service_log.clone().map(LogTarget::Service)
        } else {
            self.supervisor.get(module_id).map(LogTarget::Module)
        }
    }

    pub(super) async fn handle_supervisor_logs(
        &self,
        frame: Frame,
        module_id: String,
        options: SupervisorLogOptions,
        before: Option<String>,
    ) -> Result<Vec<Frame>, RouterError> {
        let Some(target) = self.log_target(&module_id) else {
            return Ok(vec![unknown_log_module(&frame, &module_id)?]);
        };
        let query = match target.query(options, before.as_deref()) {
            Ok(query) => query,
            Err(error) => return Ok(vec![log_page_error(&frame, &module_id, error)?]),
        };
        match log_io(move || logs::read(target.id(), target.dirs(), &query, false)).await {
            Ok((page, _)) => Ok(vec![control_response_body_frame(
                &frame,
                &ClientControlResponse::SupervisorLogs { module_id, page },
                "ClientControlResponse::SupervisorLogs",
            )?]),
            Err(error) => Ok(vec![log_page_error(&frame, &module_id, error)?]),
        }
    }

    pub(super) fn handle_supervisor_logs_subscribe(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
        module_id: String,
        options: SupervisorLogOptions,
    ) -> Result<Vec<Frame>, RouterError> {
        let Some(target) = self.log_target(&module_id) else {
            return Ok(vec![unknown_log_module(&frame, &module_id)?]);
        };
        let query = match target.query(options, None) {
            Ok(query) => query,
            Err(error) => return Ok(vec![log_page_error(&frame, &module_id, error)?]),
        };
        let key = (ctx.connection_id, frame.header.corr);
        let mut streams = self.log_streams.lock().unwrap_or_else(|p| p.into_inner());
        streams.retain(|_, task| !task.is_finished());
        if streams.contains_key(&key) {
            return Ok(vec![control_error_frame(
                &frame,
                "duplicate_subscription",
                "log subscription correlation id already in use",
            )?]);
        }
        if streams.keys().filter(|(owner, _)| *owner == key.0).count() >= MAX_LOG_WATCHES {
            return Ok(vec![control_error_frame(
                &frame,
                "log_watch_limit",
                "a connection may open at most 24 log subscriptions",
            )?]);
        }
        let stream = LogStream {
            supervisor: self.supervisor.clone(),
            target,
            frame,
            query,
            sink: ctx.egress.clone(),
        };
        let work = ctx.egress.detached_control_work(key.1);
        let task = tokio::spawn(
            async move {
                let _work = work;
                stream.run().await;
            }
            .with_current_subscriber(),
        );
        streams.insert(key, task.abort_handle());
        Ok(Vec::new())
    }

    pub(super) fn cancel_log_subscription(&self, connection: ConnectionId, corr: u64) -> bool {
        let task = self
            .log_streams
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&(connection, corr));
        if let Some(task) = task.filter(|task| !task.is_finished()) {
            task.abort();
            true
        } else {
            false
        }
    }

    pub(super) fn remove_log_subscribers(&self, connection: ConnectionId) {
        self.log_streams
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|(owner, _), task| {
                if *owner == connection {
                    task.abort();
                    false
                } else {
                    true
                }
            });
    }
}

fn unknown_log_module(frame: &Frame, module_id: &str) -> Result<Frame, RouterError> {
    control_error_frame(
        frame,
        "unknown_module",
        format!("module_id '{module_id}' is not supervised"),
    )
}

fn log_page_error(
    frame: &Frame,
    module_id: &str,
    error: logs::PageError,
) -> Result<Frame, RouterError> {
    match error {
        logs::PageError::Invalid(message) => control_error_frame(frame, "invalid_request", message),
        logs::PageError::StaleCursor => control_error_frame(
            frame,
            "log_cursor_stale",
            "The log changed since the last page. Load it again from the newest lines.",
        ),
        logs::PageError::Failed(error) => {
            warn!(module_id, %error, "failed to read module logs");
            control_error_frame(frame, "log_read_failed", "failed to read module logs")
        }
    }
}

#[derive(Clone)]
pub(super) struct ServiceLog {
    dirs: LogDirs,
    incarnation: String,
}

#[derive(Clone)]
enum LogTarget {
    Module(SupervisedModule),
    Service(ServiceLog),
}

impl LogTarget {
    fn id(&self) -> &str {
        match self {
            Self::Module(module) => module.module_id(),
            Self::Service(_) => SERVICE_LOG_ID,
        }
    }

    fn dirs(&self) -> LogDirs {
        match self {
            Self::Module(module) => module.log_dirs(),
            Self::Service(service) => service.dirs.clone(),
        }
    }

    fn query(
        &self,
        options: SupervisorLogOptions,
        before: Option<&str>,
    ) -> Result<logs::LogQuery, logs::PageError> {
        let query = logs::LogQuery::new(self.id(), options, before)?;
        match self {
            Self::Module(_) => Ok(query),
            Self::Service(service) => query.for_service(&service.incarnation),
        }
    }
}

struct LogStream {
    supervisor: SupervisorHandle,
    target: LogTarget,
    frame: Frame,
    query: logs::LogQuery,
    sink: FrameSink,
}

impl LogStream {
    fn removed(&self) -> bool {
        matches!(&self.target, LogTarget::Module(module)
            if module.is_removed() || !self.supervisor.is_configured(module.module_id()))
    }

    async fn run(self) {
        let module_id = self.target.id();
        let result = tokio::select! {
            biased;
            () = async {
                while !self.removed() {
                    tokio::time::sleep(LOG_POLL_INTERVAL).await;
                }
            } => control_error_frame(&self.frame, "module_removed", format!("module_id '{module_id}' was removed")),
            result = self.stream() => match result {
                Ok(()) => return,
                Err(error) => log_page_error(&self.frame, module_id, error),
            },
        };
        if let Ok(end) = result {
            let _ = self.sink.send(end).await;
        }
    }

    async fn stream(&self) -> Result<(), logs::PageError> {
        let module_id = self.target.id().to_owned();
        let target = self.target.clone();
        let query = self.query.clone();
        let (page, mut follower) =
            log_io(move || logs::read(target.id(), target.dirs(), &query, true)).await?;
        if !self
            .push(SupervisorLogPush::snapshot(module_id.clone(), page))
            .await?
        {
            return Ok(());
        }

        loop {
            tokio::time::sleep(LOG_POLL_INTERVAL).await;
            let query = self.query.clone();
            let (next_follower, lines) = log_io(move || {
                let lines = logs::poll(&mut follower, &query)?;
                Ok::<_, LogError>((follower, lines))
            })
            .await?;
            follower = next_follower;
            for line in lines {
                if !self
                    .push(SupervisorLogPush::line(module_id.clone(), line))
                    .await?
                {
                    return Ok(());
                }
            }
        }
    }

    async fn push(&self, push: SupervisorLogPush) -> Result<bool, LogError> {
        let body = serde_json::to_vec(&push).map_err(|error| LogError(error.to_string()))?;
        let frame = Frame::build_with_version(
            response_version(&self.frame),
            FrameType::StreamData,
            control_flags(),
            0,
            0,
            self.frame.header.corr,
            body,
        )
        .map_err(|error| LogError(error.to_string()))?;
        let sent = if matches!(self.target, LogTarget::Service(_)) {
            self.sink.send_without_write_diagnostic(frame).await
        } else {
            self.sink.send(frame).await
        };
        Ok(sent.is_ok())
    }
}
