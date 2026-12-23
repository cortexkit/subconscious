//! A planned stop must not end the process while the live-children record is
//! still being written. The record write is held in its hook, so these tests
//! never depend on how fast a disk is.

use super::*;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc,
};

struct Fixture {
    dir: cortexkit_test_support::ScratchDir,
    supervisor: Supervisor,
    _module: SupervisedModule,
    /// Resolves when the write of the empty record has begun.
    entered: tokio::sync::mpsc::UnboundedReceiver<()>,
    /// Lets that write go on. Dropping it does the same.
    release: Option<mpsc::Sender<()>>,
}

impl Fixture {
    fn record(&self) -> PathBuf {
        self.dir.join("live-children.json")
    }

    /// One running module, and a hook that holds the first write that no
    /// longer lists it.
    async fn new(label: &str, handle: Option<&SupervisorHandle>) -> Self {
        let dir = cortexkit_test_support::ScratchDir::new(label);
        let mut supervisor =
            Supervisor::new_for_test(Arc::new(Registry::default()), RestartPolicy::default())
                .with_live_children_record(dir.join("live-children.json"));
        if let Some(handle) = handle {
            supervisor = supervisor.with_handle(handle.clone());
        }
        let module = supervisor
            .supervise_configured(
                ModuleSpec {
                    script: None,
                    module_id: "stopping".into(),
                    program: "/bin/sleep".into(),
                    args: vec!["600".into()],
                    env: vec![],
                    reserved: false,
                    reserved_prefixes: vec![],
                    protocol: ModuleProtocol::None,
                    overlap: Default::default(),
                    carry_containment: false,
                },
                true,
            )
            .unwrap();
        timeout(Duration::from_secs(10), async {
            while lock_snapshot(&module.inner.snapshot)
                .unwrap()
                .reported_pid()
                .is_none()
            {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the module started");
        let (entered_tx, entered) = tokio::sync::mpsc::unbounded_channel();
        let (release, held) = mpsc::channel::<()>();
        let held = Mutex::new(held);
        let armed = AtomicBool::new(true);
        supervisor
            .child_roster
            .set_record_write_hook_for_test(move |live| {
                if live.is_empty() && armed.swap(false, Ordering::SeqCst) {
                    let _ = entered_tx.send(());
                    let _ = held.lock().unwrap().recv();
                }
            });
        Self {
            dir,
            supervisor,
            _module: module,
            entered,
            release: Some(release),
        }
    }

    /// The names in the record, and every temporary file beside it.
    fn on_disk(&self) -> (Vec<String>, Vec<String>) {
        let named = crate::live_children::read_record(&self.record())
            .unwrap()
            .into_iter()
            .map(|child| child.module_id)
            .collect();
        let temporary = std::fs::read_dir(&*self.dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        (named, temporary)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_shutdown_ends_only_after_the_last_record_write() {
    let mut fixture = Fixture::new("shutdown-last-record-write", None).await;
    fixture.supervisor.begin_daemon_shutdown();
    let shutdown = fixture.supervisor.end_children_for_daemon_shutdown(
        Some(Instant::now()),
        false,
        std::future::pending(),
    );
    tokio::pin!(shutdown);
    tokio::select! {
        biased;
        () = shutdown.as_mut() => panic!("shutdown ended while the last record write was held"),
        () = fixture.supervisor.child_roster.record_wait_started_for_test() => {}
    }
    fixture.entered.recv().await.unwrap();
    assert_eq!(
        fixture.on_disk().0,
        ["stopping"],
        "the held write must not have replaced the record yet"
    );
    drop(fixture.release.take());
    shutdown.await;
    assert_eq!(fixture.on_disk(), (vec![], vec![]));
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);
impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl Log {
    /// Collect what this thread logs. The shutdown future runs on the test's
    /// own thread, so its warning lands here.
    fn capture(&self) -> tracing::subscriber::DefaultGuard {
        let log = self.clone();
        tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(move || log.clone())
                .with_ansi(false)
                .finish(),
        )
    }
    fn out_of_time_warnings(&self) -> usize {
        String::from_utf8_lossy(&self.0.lock().unwrap())
            .lines()
            .filter(|line| line.contains("WARN") && line.contains("the time for stopping ran out"))
            .count()
    }
}

/// With no signal budget left, a stuck write gets the time of the journal
/// flush and no more. The write stays held until the test has checked that.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stuck_record_write_ends_the_stop_at_its_limit_with_one_warning() {
    let fixture = Fixture::new("shutdown-stuck-record-write", None).await;
    let log = Log::default();
    let _capture = log.capture();
    fixture.supervisor.begin_daemon_shutdown();
    timeout(
        Duration::from_secs(20),
        fixture.supervisor.end_children_for_daemon_shutdown(
            Some(Instant::now() - Duration::from_secs(29)),
            false,
            std::future::pending(),
        ),
    )
    .await
    .expect("a stuck record write must not hold the stop past its limit");
    assert_eq!(log.out_of_time_warnings(), 1);
}

/// The stop has almost its whole signal budget left, but a second SIGTERM
/// asks it to hurry.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_sigterm_cuts_the_wait_for_a_stuck_record_write() {
    let fixture = Fixture::new("shutdown-stuck-record-escalated", None).await;
    let log = Log::default();
    let _capture = log.capture();
    fixture.supervisor.begin_daemon_shutdown();
    let roster = fixture.supervisor.child_roster.clone();
    timeout(
        Duration::from_secs(20),
        fixture.supervisor.end_children_for_daemon_shutdown(
            Some(Instant::now()),
            false,
            async move { roster.record_wait_started_for_test().await },
        ),
    )
    .await
    .expect("a second SIGTERM must cut the wait for a stuck record write");
    assert_eq!(log.out_of_time_warnings(), 1);
}

/// An in-place upgrade replaces the process image, which ends every other
/// thread at once. It needs no wait of its own: the step that stops the
/// modules it does not carry answers only after their record write.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upgrades_module_stop_answers_only_after_its_record_write() {
    let handle = SupervisorHandle::new();
    let mut fixture = Fixture::new("upgrade-stop-record-write", Some(&handle)).await;
    let attempt = handle.begin_upgrade().unwrap();
    let stop = attempt.stop_restarting(vec!["stopping".into()]);
    tokio::pin!(stop);
    tokio::select! {
        biased;
        _ = stop.as_mut() => panic!("the upgrade's stop answered before its record write began"),
        _ = fixture.entered.recv() => {}
    }
    assert_eq!(fixture.on_disk().0, ["stopping"]);
    drop(fixture.release.take());
    assert!(stop.await["stopping"].is_ok());
    assert_eq!(fixture.on_disk(), (vec![], vec![]));
}
