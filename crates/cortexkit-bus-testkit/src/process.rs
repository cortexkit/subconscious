use std::{
    process::Child,
    time::{Duration, Instant},
};

use subc_os::Signal;

/// Retain the child until it is reaped, including during startup failures.
pub(crate) struct Process(pub Child);

impl Drop for Process {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(Some(_))) {
            return;
        }
        // Windows has no way to ask, so there's nothing to wait for.
        let asked = subc_os::Process::open(self.0.id())
            .is_ok_and(|process| process.is_some_and(|it| it.signal(Signal::Terminate).is_ok()));
        let deadline = Instant::now() + Duration::from_secs(10);
        while asked && Instant::now() < deadline {
            if matches!(self.0.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_process_that_cant_be_asked_ends_at_once() {
        let program = std::env::current_exe().unwrap();
        let child = std::process::Command::new(program)
            .args(["--exact", "process::tests::sleeps", "--ignored"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let before = Instant::now();
        drop(Process(child));
        assert!(before.elapsed() < Duration::from_secs(8));
    }

    #[test]
    #[ignore = "the process that the other test ends"]
    fn sleeps() {
        std::thread::sleep(Duration::from_secs(60));
    }
}
