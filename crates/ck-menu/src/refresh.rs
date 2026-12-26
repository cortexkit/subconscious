//! Schedule stack/module observations on the tray thread; run each job off it.

use std::{
    io::{self, Read},
    process::{Child, Command, ExitStatus, Stdio},
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
    time::{Duration, Instant},
};

use serde_json::Value;

use crate::{
    commands::{Background, Commands},
    model::{
        ManagerState, ModuleList, ModuleRow, PendingAction, StackStatus, StatusRead, StatusSource,
    },
};

const OPEN_INTERVAL: Duration = Duration::from_secs(30);
const CLOSED_INTERVAL: Duration = Duration::from_secs(120);
const FAST_INTERVAL: Duration = Duration::from_secs(5);
const FAST_LIMIT: Duration = Duration::from_secs(120);
const READ_TIMEOUT: Duration = Duration::from_secs(10);
const CHILD_POLL: Duration = Duration::from_millis(20);

/// The time from one read of the state to the next.
fn read_interval(menu_open: bool, transitioning: bool) -> Duration {
    if transitioning {
        FAST_INTERVAL
    } else if menu_open {
        OPEN_INTERVAL
    } else {
        CLOSED_INTERVAL
    }
}

/// Own on the tray thread after the native backend is available. Call `tick`
/// after events and on a timer, and send any returned job to a worker.
#[derive(Default)]
pub struct Refresh {
    last_started: Option<Instant>,
    in_flight: Option<Instant>,
    last_interactive_end: Option<Instant>,
    interactive_requested: bool,
    scheduled_requested: bool,
    transition_since: Option<Instant>,
    unreachable_since: Option<Instant>,
    last_status: Option<StackStatus>,
    status_current: bool,
    last_modules: Option<Vec<ModuleRow>>,
    modules_current: bool,
}

impl Refresh {
    pub fn menu_opened(&mut self, now: Instant) {
        if self
            .last_started
            .is_none_or(|last| now - last > FAST_INTERVAL)
        {
            self.scheduled_requested = true;
        }
    }

    /// Call for every completion, even one that does not show a dialog.
    /// Pass `commands::Completion::finished_at`, not its delivery time.
    pub fn interactive_finished(&mut self, finished_at: Instant) {
        self.last_interactive_end = self.last_interactive_end.max(Some(finished_at));
        self.interactive_requested = true;
    }

    pub fn busy(&self) -> bool {
        self.in_flight.is_some()
    }

    pub fn tick(
        &mut self,
        now: Instant,
        pending: Option<PendingAction<'_>>,
        menu_open: bool,
    ) -> Option<RefreshJob> {
        let transitioning = matches!(
            pending,
            Some(PendingAction::Stack(_) | PendingAction::Module { .. })
        ) || self.unreachable_since.is_some()
            || (self.modules_current
                && self.last_modules.iter().flatten().any(|row| {
                    matches!(
                        row.state.as_str(),
                        "starting" | "stopping" | "restarting" | "draining"
                    )
                }));
        if transitioning {
            self.transition_since.get_or_insert(now);
        } else {
            self.transition_since = None;
        }
        let interval = read_interval(
            menu_open,
            self.transition_since
                .is_some_and(|since| now - since < FAST_LIMIT),
        );
        self.scheduled_requested |= self.last_started.is_none_or(|last| now - last >= interval);
        if self.in_flight.is_some() || (!self.interactive_requested && !self.scheduled_requested) {
            return None;
        }
        self.scheduled_requested = false;
        self.interactive_requested = false;
        self.last_started = Some(now);
        self.in_flight = Some(now);
        Some(RefreshJob { started: now })
    }

    /// Release the single-flight claim and apply an observation, if not superseded.
    /// Deliver known interactive completions before background completions.
    pub fn complete(&mut self, cycle: RefreshResult, now: Instant, mut log: impl FnMut(&str)) {
        if self.in_flight != Some(cycle.started) {
            return;
        }
        self.in_flight = None;
        for error in &cycle.errors {
            log(error);
        }
        if self
            .last_interactive_end
            .is_some_and(|end| cycle.started < end)
        {
            return;
        }

        self.status_current = cycle.status.is_some();
        if let Some(status) = cycle.status {
            self.last_status = Some(status);
        }
        if cycle.status.is_some_and(|status| {
            status.source != StatusSource::Daemon && status.manager == ManagerState::Running
        }) {
            self.unreachable_since.get_or_insert(now);
        } else {
            self.unreachable_since = None;
        }
        self.modules_current = cycle.modules.is_some();
        if let Some(modules) = cycle.modules {
            self.last_modules = Some(modules);
        }
    }

    pub fn status(&self, now: Instant) -> StatusRead<'_> {
        match self.last_status.as_ref().filter(|_| self.status_current) {
            Some(status) => StatusRead::Current {
                status,
                daemon_unreachable_for: self
                    .unreachable_since
                    .map_or(Duration::ZERO, |start| now - start),
            },
            None => StatusRead::Failed {
                last_success: self.last_status.as_ref(),
            },
        }
    }

    pub fn modules(&self) -> ModuleList<'_> {
        let last_success = self.last_modules.as_deref();
        match last_success.filter(|_| self.modules_current) {
            Some(rows) => ModuleList::Current(rows),
            None => ModuleList::Unavailable { last_success },
        }
    }
}

#[must_use = "run the job off the tray thread and return its result to Refresh::complete"]
pub struct RefreshJob {
    started: Instant,
}

#[must_use = "return the result to Refresh::complete"]
pub struct RefreshResult {
    started: Instant,
    status: Option<StackStatus>,
    modules: Option<Vec<ModuleRow>>,
    errors: Vec<String>,
}

impl RefreshJob {
    pub fn run(self, commands: &Commands) -> RefreshResult {
        self.run_with(|action| {
            capture_until(Instant::now, thread::sleep, || {
                ChildRead::start(commands.background(action))
            })
        })
    }

    fn run_with(self, mut read: impl FnMut(Background) -> io::Result<Vec<u8>>) -> RefreshResult {
        let mut errors = Vec::new();
        let status = read_json(
            &mut read,
            Background::StackStatus,
            "ck stack status",
            |value| {
                let status = StackStatus::from_json(value)?;
                Some((status, ModuleRow::list_from_status(value)))
            },
            &mut errors,
        );
        let (status, modules) = status.unzip();
        let modules = match status {
            Some(StackStatus {
                source: StatusSource::Daemon,
                ..
            }) => modules.flatten().or_else(|| {
                read_json(
                    &mut read,
                    Background::ModuleList,
                    "ck module list",
                    ModuleRow::list_from_json,
                    &mut errors,
                )
            }),
            _ => None,
        };
        RefreshResult {
            started: self.started,
            status,
            modules,
            errors,
        }
    }
}

fn read_json<T>(
    read: &mut impl FnMut(Background) -> io::Result<Vec<u8>>,
    action: Background,
    name: &str,
    decode: impl FnOnce(&Value) -> Option<T>,
    errors: &mut Vec<String>,
) -> Option<T> {
    let result = read(action).and_then(|stdout| {
        let value = serde_json::from_slice(&stdout)?;
        decode(&value).ok_or_else(|| io::Error::other("unexpected JSON result"))
    });
    match result {
        Ok(decoded) => Some(decoded),
        Err(error) => {
            errors.push(format!("{name}: {error}"));
            None
        }
    }
}

trait ReadProcess {
    fn try_output(&mut self) -> io::Result<Option<Vec<u8>>>;
}

fn capture_until<R: ReadProcess>(
    mut now: impl FnMut() -> Instant,
    mut sleep: impl FnMut(Duration),
    spawn: impl FnOnce() -> io::Result<R>,
) -> io::Result<Vec<u8>> {
    let deadline = now() + READ_TIMEOUT;
    let mut process = spawn()?;
    loop {
        let remaining = deadline.saturating_duration_since(now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "read timed out after 10 s",
            ));
        }
        if let Some(output) = process.try_output()? {
            return Ok(output);
        }
        sleep(CHILD_POLL.min(remaining));
    }
}

struct ChildRead {
    child: Child,
    status: Option<ExitStatus>,
    reader: Receiver<io::Result<Vec<u8>>>,
    stdout: Option<Vec<u8>>,
}

impl ChildRead {
    fn start(mut command: Command) -> io::Result<Self> {
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut pipe = child.stdout.take().expect("piped stdout");
        let (send, reader) = mpsc::channel();
        let read = Self {
            child,
            status: None,
            reader,
            stdout: None,
        };
        // Drain stdout while the child runs, so a large module list cannot fill the pipe.
        thread::Builder::new()
            .name("ck-menu-read".into())
            .spawn(move || {
                let mut bytes = Vec::new();
                let result = pipe.read_to_end(&mut bytes).map(|_| bytes);
                let _ = send.send(result);
            })?;
        Ok(read)
    }
}

impl ReadProcess for ChildRead {
    fn try_output(&mut self) -> io::Result<Option<Vec<u8>>> {
        if self.status.is_none() {
            self.status = self.child.try_wait()?;
        }
        if let Some(status) = self.status.filter(|status| !status.success()) {
            return Err(io::Error::other(format!("{status}")));
        }
        if self.stdout.is_none() {
            match self.reader.try_recv() {
                Ok(result) => self.stdout = Some(result?),
                Err(TryRecvError::Empty) => (),
                Err(TryRecvError::Disconnected) => {
                    return Err(io::Error::other("stdout reader stopped"))
                }
            }
        }
        Ok(self.status.and_then(|_| self.stdout.take()))
    }
}

impl Drop for ChildRead {
    fn drop(&mut self) {
        if self.status.is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        // Never join the reader here: a descendant may still hold the pipe open.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const DAEMON: &[u8] = br#"{"source":"daemon","manager":"running"}"#;
    const STARTING: &[u8] = br#"{"source":"manager+roster","manager":"running"}"#;
    const STOPPED: &[u8] =
        br#"{"source":"manager+roster","manager":"loaded","stopped_by_person":true}"#;
    const RUNNING: &[u8] =
        br#"{"modules":[{"module_id":"one","state":"running","enabled":true,"health":"ok"}]}"#;
    const MODULE_STOPPED: &[u8] =
        br#"{"modules":[{"module_id":"one","state":"disabled","enabled":false,"health":"ok"}]}"#;
    const DRAINING: &[u8] =
        br#"{"modules":[{"module_id":"one","state":"draining","enabled":false,"health":"ok"}]}"#;

    struct Clock {
        origin: Instant,
        elapsed: Cell<Duration>,
    }

    impl Clock {
        fn new() -> Self {
            Self {
                origin: Instant::now(),
                elapsed: Cell::new(Duration::ZERO),
            }
        }

        fn now(&self) -> Instant {
            self.origin + self.elapsed.get()
        }

        fn at(&self, secs: u64) -> Instant {
            self.origin + Duration::from_secs(secs)
        }

        fn set(&self, secs: u64) {
            assert!(self.at(secs) >= self.now());
            self.elapsed.set(Duration::from_secs(secs));
        }

        fn advance(&self, step: Duration) {
            self.elapsed.set(self.elapsed.get() + step);
        }
    }

    struct SimulatedRead<'a> {
        clock: &'a Clock,
        ready: Instant,
        output: Option<&'static [u8]>,
        killed: &'a Cell<Option<Instant>>,
    }

    impl ReadProcess for SimulatedRead<'_> {
        fn try_output(&mut self) -> io::Result<Option<Vec<u8>>> {
            Ok((self.clock.now() >= self.ready).then(|| self.output.take().unwrap().to_vec()))
        }
    }

    impl Drop for SimulatedRead<'_> {
        fn drop(&mut self) {
            if self.output.is_some() {
                self.killed.set(Some(self.clock.now()));
            }
        }
    }

    // Both successful and stalled reads go through the deadline loop used by a real job.
    fn cycle(
        job: RefreshJob,
        clock: &Clock,
        stack: Option<&'static [u8]>,
        list: Option<&'static [u8]>,
        killed: &Cell<Option<Instant>>,
    ) -> RefreshResult {
        job.run_with(|action| {
            let output = match action {
                Background::StackStatus => stack,
                Background::ModuleList => {
                    assert_eq!(stack, Some(DAEMON));
                    list
                }
                Background::UpdateCheck => panic!("a refresh does not check for updates"),
            };
            capture_until(
                || clock.now(),
                |step| clock.advance(step),
                || {
                    Ok(SimulatedRead {
                        clock,
                        ready: clock.now()
                            + if output.is_some() {
                                Duration::from_millis(400)
                            } else {
                                Duration::from_secs(60)
                            },
                        output: Some(output.unwrap_or_default()),
                        killed,
                    })
                },
            )
        })
    }

    #[test]
    fn polls_external_changes_on_start_to_start_cadence_with_nonzero_latency() {
        let clock = Clock::new();
        let mut refresh = Refresh::default();
        let mut observe = |at, status, rows| {
            clock.set(at);
            let job = refresh.tick(clock.now(), None, true).expect("timer cycle");
            assert_eq!(job.started, clock.at(at));
            let result = cycle(job, &clock, Some(status), rows, &Cell::new(None));
            assert!(clock.now() > clock.at(at));
            refresh.complete(result, clock.now(), |error| panic!("{error}"));
            match refresh.status(clock.now()) {
                StatusRead::Current { status, .. } => match refresh.modules() {
                    ModuleList::Current(rows) => (status.source, Some(rows[0].enabled)),
                    ModuleList::Unavailable { .. } => (status.source, None),
                },
                StatusRead::Failed { .. } => panic!("expected current status"),
            }
        };
        // Changes happen outside the menu just after each previous cycle finishes.
        assert_eq!(
            observe(0, DAEMON, Some(RUNNING)),
            (StatusSource::Daemon, Some(true))
        );
        assert_eq!(
            observe(30, DAEMON, Some(MODULE_STOPPED)),
            (StatusSource::Daemon, Some(false))
        );
        assert_eq!(
            observe(60, STOPPED, None),
            (StatusSource::ManagerAndRoster, None)
        );
        assert_eq!(
            observe(90, DAEMON, Some(RUNNING)),
            (StatusSource::Daemon, Some(true))
        );
    }

    #[test]
    fn one_command_is_enough_when_the_status_has_the_modules() {
        let status = |menu: &str| {
            let menu = format!(r#"{{"source":"daemon","manager":"running"{menu}}}"#);
            menu.into_bytes()
        };
        let list = String::from_utf8(RUNNING.to_vec()).unwrap();
        for (output, reads) in [
            (status(&format!(r#","menu":{list}"#)), 1),
            // An older ck, and a view this menu can't read.
            (status(""), 2),
            (status(r#","menu":{"modules":[{"module_id":"one"}]}"#), 2),
        ] {
            let mut refresh = Refresh::default();
            let now = Instant::now();
            let mut asked = Vec::new();
            let result = refresh.tick(now, None, true).unwrap().run_with(|action| {
                asked.push(action);
                Ok(match action {
                    Background::StackStatus => output.clone(),
                    Background::ModuleList => RUNNING.into(),
                    Background::UpdateCheck => panic!("a refresh does not check for updates"),
                })
            });
            assert_eq!(asked.len(), reads, "{asked:?}");
            refresh.complete(result, now, |error| panic!("{error}"));
            assert!(matches!(
                refresh.modules(),
                ModuleList::Current([row]) if row.id == "one" && row.enabled && row.health == "ok"
            ));
        }
    }

    #[test]
    fn a_closed_menu_reads_every_two_minutes_and_at_once_when_it_opens() {
        let minutes = |n: u64| Duration::from_secs(n * 60);
        assert_eq!(read_interval(false, false), minutes(2));
        assert_eq!(read_interval(true, false), Duration::from_secs(30));
        assert_eq!(read_interval(false, true), FAST_INTERVAL);
        assert_eq!(read_interval(true, true), FAST_INTERVAL);

        let clock = Clock::new();
        let mut refresh = Refresh::default();
        let mut read = |at, opened| {
            if opened {
                refresh.menu_opened(clock.at(at));
            }
            let job = refresh.tick(clock.at(at), None, false);
            let started = job.is_some();
            assert_eq!(refresh.busy(), started);
            if let Some(job) = job {
                let result = job.run_with(|_| Ok(STOPPED.into()));
                refresh.complete(result, clock.at(at), |_| {});
            }
            started
        };
        assert!(read(0, false));
        assert!(!read(119, false));
        assert!(read(120, false));
        assert!(read(140, true));
        assert!(!read(259, false));
        assert!(read(260, false));
    }

    #[test]
    fn each_stalled_read_is_killed_at_its_own_deadline_and_not_a_stop() {
        let clock = Clock::new();
        let killed = Cell::new(None);
        let mut refresh = Refresh::default();
        let mut errors = Vec::new();
        for (start, status, list) in [
            (0, Some(DAEMON), Some(RUNNING)),
            (30, Some(DAEMON), None),
            (60, None, None),
        ] {
            clock.set(start);
            let job = refresh.tick(clock.now(), None, true).unwrap();
            let result = cycle(job, &clock, status, list, &killed);
            refresh.complete(result, clock.now(), |err| errors.push(err.to_owned()));
            if start == 30 {
                assert_eq!(
                    killed.get(),
                    Some(clock.at(40) + Duration::from_millis(400))
                );
                assert!(matches!(
                    refresh.status(clock.now()),
                    StatusRead::Current { .. }
                ));
                assert!(
                    matches!(refresh.modules(), ModuleList::Unavailable { last_success: Some(rows) } if rows[0].enabled)
                );
            }
        }
        assert_eq!(killed.get(), Some(clock.at(70)));
        assert!(matches!(
            refresh.status(clock.now()),
            StatusRead::Failed { .. }
        ));
        assert_eq!(
            errors,
            [
                "ck module list: read timed out after 10 s",
                "ck stack status: read timed out after 10 s"
            ]
        );
    }

    #[test]
    fn merges_open_and_timer_triggers_and_keeps_the_open_floor() {
        let clock = Clock::new();
        let mut refresh = Refresh::default();
        let first = refresh.tick(clock.at(0), None, true).unwrap();
        refresh.menu_opened(clock.at(4));
        assert!(refresh.tick(clock.at(4), None, true).is_none());
        refresh.complete(first.run_with(|_| Ok(STOPPED.into())), clock.at(4), |_| {});
        assert!(refresh.tick(clock.at(5), None, true).is_none());

        refresh.menu_opened(clock.at(6));
        let second = refresh.tick(clock.at(6), None, true).unwrap();
        for at in [12, 14, 36] {
            refresh.menu_opened(clock.at(at));
            assert!(refresh.tick(clock.at(at), None, true).is_none());
        }
        refresh.complete(
            second.run_with(|_| Ok(STOPPED.into())),
            clock.at(37),
            |_| {},
        );
        let follow_up = refresh.tick(clock.at(37), None, true).unwrap();
        refresh.complete(
            follow_up.run_with(|_| Ok(STOPPED.into())),
            clock.at(38),
            |_| {},
        );
        assert!(refresh.tick(clock.at(42), None, true).is_none());
        assert!(refresh.tick(clock.at(66), None, true).is_none());
        assert!(refresh.tick(clock.at(67), None, true).is_some());
    }

    #[test]
    fn discards_pre_command_cycles_and_runs_follow_up_without_waiting_for_floor() {
        let clock = Clock::new();
        let mut refresh = Refresh::default();
        let first = refresh.tick(clock.at(0), None, true).unwrap();
        refresh.interactive_finished(clock.at(1));
        assert!(refresh.tick(clock.at(1), None, true).is_none());
        refresh.complete(first.run_with(|_| Ok(STOPPED.into())), clock.at(2), |_| {});
        assert!(matches!(
            refresh.status(clock.at(2)),
            StatusRead::Failed { last_success: None }
        ));
        let follow_up = refresh.tick(clock.at(2), None, true).unwrap();
        let result = follow_up.run_with(|action| {
            Ok(match action {
                Background::StackStatus => DAEMON,
                Background::ModuleList => RUNNING,
                _ => panic!("unexpected command"),
            }
            .into())
        });
        refresh.complete(result, clock.at(3), |_| {});
        assert!(
            matches!(refresh.status(clock.at(3)), StatusRead::Current { status, .. } if status.source == StatusSource::Daemon)
        );
    }

    #[test]
    fn polls_transitions_at_five_seconds_then_returns_to_normal_cadence() {
        for (status, list) in [(STARTING, None), (DAEMON, Some(DRAINING))] {
            let clock = Clock::new();
            let killed = Cell::new(None);
            let mut refresh = Refresh::default();
            for at in (0..=120).step_by(5) {
                clock.set(at);
                let job = refresh.tick(clock.now(), None, true).unwrap();
                let result = cycle(job, &clock, Some(status), list, &killed);
                refresh.complete(result, clock.now(), |_| {});
                assert!(refresh.tick(clock.now(), None, true).is_none());
            }
            assert!(refresh.tick(clock.at(125), None, true).is_none());
            assert!(refresh.tick(clock.at(149), None, true).is_none());
            assert!(refresh.tick(clock.at(150), None, true).is_some());
            if status == STARTING {
                assert!(
                    matches!(refresh.status(clock.at(150)), StatusRead::Current { daemon_unreachable_for, .. }
                    if daemon_unreachable_for == Duration::from_millis(149_600))
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn deadline_reaps_a_real_child() {
        let clock = Clock::new();
        let pid = Cell::new(None);
        let result = capture_until(
            || clock.now(),
            |step| clock.advance(step),
            || {
                let mut command = Command::new("/bin/sleep");
                command.arg("60");
                let read = ChildRead::start(command)?;
                pid.set(Some(read.child.id()));
                Ok(read)
            },
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(!Command::new("/bin/kill")
            .args(["-0", &pid.get().unwrap().to_string()])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success());
    }
}
