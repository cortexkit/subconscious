use super::*;
use std::future::Future;
use subc_client_rs::{CallProgress, CallReply, CancelHandle, CancelOutcome};
use tokio::sync::{mpsc, Semaphore};

const PROVIDER: &str = "subc-client-rs-call-progress";
const SILENCE_LIMIT: Duration = Duration::from_secs(5);

struct ProgressProvider {
    started: mpsc::UnboundedSender<Vec<u8>>,
    send_update: Arc<Semaphore>,
    finish: Arc<Semaphore>,
}

#[async_trait]
impl ModuleHandler for ProgressProvider {
    async fn handle(&self, ctx: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
        self.started.send(body.clone()).unwrap();
        let work = async {
            if body == b"silent" {
                std::future::pending::<()>().await;
            }
            self.send_update.acquire().await.unwrap().forget();
            ctx.push(b"still working".to_vec()).await.unwrap();
            self.finish.acquire().await.unwrap().forget();
        };
        tokio::select! {
            () = ctx.cancelled() => HandlerOutcome::Error {
                code: "cancelled".into(),
                message: "cancelled after silence".into(),
            },
            () = work => HandlerOutcome::Response(body),
        }
    }
}

async fn reply_with_silence_limit(
    cancel: CancelHandle,
    mut progress: CallProgress,
    reply: impl Future<Output = Result<CallReply, CallError>>,
    observed: mpsc::UnboundedSender<Vec<u8>>,
) -> (Option<CancelOutcome>, Result<CallReply, CallError>) {
    let silence = sleep(SILENCE_LIMIT);
    tokio::pin!(silence, reply);
    loop {
        tokio::select! {
            biased;
            result = &mut reply => return (None, result),
            Some(body) = progress.next() => {
                silence.as_mut().reset(progress.last_frame_at().unwrap() + SILENCE_LIMIT);
                observed.send(body).unwrap();
            }
            () = &mut silence => return (Some(cancel.cancel().await), reply.await),
        }
    }
}

#[tokio::test]
async fn only_the_silent_call_is_cancelled_on_a_shared_route() {
    let workspace = workspace_root();
    let daemon_bin = ensure_binary(
        &workspace,
        &[
            "build",
            "--locked",
            "-p",
            "subc-core",
            "--bin",
            "ck-subc",
            "--message-format=json",
        ],
    );
    let temp = unique_temp_dir("subc-client-rs-call-progress");
    let runtime = temp.join("runtime");
    let config = temp.join("config");
    fs::create_dir_all(&runtime).unwrap();
    write_empty_config(&config);
    let daemon = spawn_daemon(&daemon_bin, &runtime, &config);
    wait_for_connection_file(&daemon.connection_file, START_TIMEOUT).await;

    let (started, mut starts) = mpsc::unbounded_channel();
    let send_update = Arc::new(Semaphore::new(0));
    let finish = Arc::new(Semaphore::new(0));
    let provider = ProgressProvider {
        started,
        send_update: Arc::clone(&send_update),
        finish: Arc::clone(&finish),
    };
    let mut manifest = inline_push_module_manifest(PROVIDER, &["work"]);
    manifest.capabilities = Some(CapabilityDeclarations {
        provides: vec!["call-keepalive/v1".into()],
        requires: Vec::new(),
        must_never_reach: Vec::new(),
    });
    let (_module, serving) = serve_with_handle(&daemon.connection_file, manifest, provider)
        .await
        .unwrap();
    let module_task = tokio::spawn(serving);
    let consumer = Arc::new(
        SubcConsumer::connect(&daemon.connection_file, fast_consumer_options())
            .await
            .unwrap(),
    );
    let route = consumer
        .open_route(
            tool_target(PROVIDER),
            BindIdentity::new("progress", "test"),
            fast_call_options(),
        )
        .await
        .unwrap();

    // Socket I/O waits on a separate daemon process. Stop the runtime from
    // jumping to a timer while the daemon is still forwarding a frame.
    tokio::time::pause();
    let (release, blocker) = std::sync::mpsc::channel::<()>();
    let hold_clock = tokio::task::spawn_blocking(move || {
        let _ = blocker.recv_timeout(START_TIMEOUT);
    });
    let (observed, mut updates) = mpsc::unbounded_channel();
    let start_call = |body: &'static [u8]| {
        let consumer = Arc::clone(&consumer);
        let observed = observed.clone();
        tokio::spawn(async move {
            let (cancel, progress, reply) = consumer.request_cancellable_with_progress(
                &route,
                body.to_vec(),
                false,
                CallOptions::default(),
            );
            reply_with_silence_limit(cancel, progress, reply, observed).await
        })
    };
    let silent = start_call(b"silent");
    let active = start_call(b"active");

    timeout(READ_TIMEOUT, async {
        let mut calls = [starts.recv().await.unwrap(), starts.recv().await.unwrap()];
        calls.sort();
        assert_eq!(calls, [b"active".to_vec(), b"silent".to_vec()]);

        tokio::time::advance(Duration::from_secs(3)).await;
        send_update.add_permits(1);
        assert_eq!(updates.recv().await.unwrap(), b"still working");
        tokio::time::advance(Duration::from_secs(3)).await;

        let (cancelled, result) = silent.await.unwrap();
        assert_eq!(cancelled, Some(CancelOutcome::Sent));
        assert_eq!(result.unwrap_err().code(), Some("cancelled"));
        assert!(!active.is_finished());
        finish.add_permits(1);
        let (cancelled, result) = active.await.unwrap();
        assert_eq!(cancelled, None);
        assert_eq!(result.unwrap().body(), b"active");
    })
    .await
    .expect("both calls should settle before the test deadline");

    drop(release);
    hold_clock.await.unwrap();
    tokio::time::resume();
    consumer.close().await;
    module_task.abort();
    let _ = module_task.await;
}
