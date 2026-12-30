//! Route installer messages without writing into an active terminal UI.

use std::cell::RefCell;

thread_local! {
    static KEPT: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
    static UPDATE_LOG: RefCell<Option<super::update_run::UpdateRun>> = const { RefCell::new(None) };
}

pub(super) fn with_update_log<T>(log: &super::update_run::UpdateRun, run: impl FnOnce() -> T) -> T {
    struct Restore(Option<super::update_run::UpdateRun>);
    impl Drop for Restore {
        fn drop(&mut self) {
            UPDATE_LOG.replace(self.0.take());
        }
    }
    let _restore = Restore(UPDATE_LOG.replace(Some(log.clone())));
    run()
}

pub(super) fn update_run() -> Option<super::update_run::UpdateRun> {
    UPDATE_LOG.with(|slot| slot.borrow().clone())
}

pub(super) fn keeping_output() -> bool {
    KEPT.with(|slot| slot.borrow().is_some())
}

/// A detail that doesn't call for action goes to the log, never to the person.
pub(super) fn log_only(line: String) {
    if let Some(run) = UPDATE_LOG.with(|slot| slot.borrow().clone()) {
        run.log(&line);
    } else {
        super::presentation::log(line);
    }
}

pub(super) fn keep<T>(run: impl FnOnce() -> T) -> (T, Vec<String>) {
    struct Restore(Option<Vec<String>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            KEPT.replace(self.0.take());
        }
    }
    let _restore = Restore(KEPT.replace(Some(Vec::new())));
    let result = run();
    (result, KEPT.take().expect("installer output is being kept"))
}

/// A warning names something the person may have to act on, such as a file
/// the installer left behind, so setup's screen keeps it visible.
pub(super) fn warning(line: String) {
    if crate::setup::presentation::is_listening() {
        crate::setup::presentation::important(format!("warning: {line}"));
        return;
    }
    emit(line, |line| eprintln!("warning: {line}"));
}

pub(super) fn warning_with_stream(line: String, app: String) {
    if crate::setup::presentation::is_listening() {
        crate::setup::presentation::emit_with_stream(
            crate::setup::presentation::SetupEvent::Notice {
                line: format!("warning: {line}"),
            },
            crate::setup::presentation::SetupEvent::Notice {
                line: format!("warning: {app}"),
            },
        );
        return;
    }
    warning(line);
}

/// Something the person should know while a step is still running.
pub(super) fn progress(line: String) {
    if crate::setup::presentation::is_listening() {
        crate::setup::presentation::important(line);
        return;
    }
    notice(line);
}

pub(super) fn notice(line: String) {
    emit(line, |line| crate::cli_output::println!("{line}"));
}

fn emit(line: String, print: impl FnOnce(String)) {
    if crate::setup::presentation::is_listening() {
        crate::setup::presentation::log(line);
        return;
    }
    let outside_the_app = KEPT.with(|kept| {
        if let Some(messages) = kept.borrow_mut().as_mut() {
            messages.push(line);
            None
        } else {
            Some(line)
        }
    });
    if let Some(line) = outside_the_app {
        print(line);
    }
}
