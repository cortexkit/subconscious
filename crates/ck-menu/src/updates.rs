//! Schedule read-only update checks independently of stack refreshes and commands.

use std::{
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use serde_json::{json, Value};

use crate::{
    commands::{Background, Commands},
    model::UpdateState,
    state_file::{unix_ms, Binaries, Cache, StateFile},
};

const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
const OPEN_AGE: Duration = Duration::from_secs(60 * 60);

/// Own on the tray thread after the native backend is available.
pub struct Updates {
    ck: PathBuf,
    menu: PathBuf,
    file: StateFile,
    cache: Cache,
    in_flight: bool,
    selected_during_check: bool,
    recheck: bool,
}

impl Updates {
    pub fn load(
        commands: &Commands,
        menu: &Path,
        state_path: PathBuf,
        mut log: impl FnMut(&str),
    ) -> Self {
        let file = StateFile(state_path);
        let cache = file.load().unwrap_or_else(|error| {
            log(&format!("could not read menu-state.json: {error}"));
            Cache::default()
        });
        let mut updates = Self {
            ck: commands.ck_path().into(),
            menu: menu.into(),
            file,
            cache,
            in_flight: false,
            selected_during_check: false,
            recheck: false,
        };
        let actual = updates.binaries();
        updates.recheck = !actual.known() || updates.cache.binaries.as_ref() != Some(&actual);
        if updates.recheck {
            updates.invalidate(&mut log);
        } else if updates
            .cache
            .result
            .as_ref()
            .is_some_and(|result| UpdateState::from_check(Some(0), Some(result)).is_none())
        {
            updates.cache.result = None;
            updates.recheck = true;
        }
        updates
    }

    pub fn busy(&self) -> bool {
        self.in_flight
    }

    /// Call on the tray timer and with `menu_opened` set on each open event.
    pub fn tick(
        &mut self,
        now: SystemTime,
        menu_opened: bool,
        mut log: impl FnMut(&str),
    ) -> Option<UpdateJob> {
        let actual = self.binaries();
        if self.cache.binaries.as_ref() != Some(&actual) {
            self.recheck = true;
            self.invalidate(&mut log);
        }
        if self.in_flight {
            return None;
        }
        let now_ms = unix_ms(now);
        let age = self
            .cache
            .last_attempt_ms
            .and_then(|last| now_ms.checked_sub(last))
            .map(Duration::from_millis);
        let interrupted = self.cache.result.is_none() && !self.cache.failed;
        let due = self.recheck
            || interrupted
            || age.is_none_or(|age| age >= CHECK_INTERVAL)
            || (menu_opened && (self.cache.stale || age.is_some_and(|age| age > OPEN_AGE)));
        if !due {
            return None;
        }
        self.recheck = false;
        self.in_flight = true;
        self.selected_during_check = false;
        self.cache.last_attempt_ms = Some(now_ms);
        self.cache.binaries = Some(actual);
        self.save(&mut log);
        Some(UpdateJob(()))
    }

    /// Call when the available-update line is selected, before opening the terminal.
    pub fn mark_stale(&mut self, mut log: impl FnMut(&str)) {
        self.cache.stale = true;
        self.selected_during_check = self.in_flight;
        self.save(&mut log);
    }

    pub fn complete(&mut self, check: UpdateResult, mut log: impl FnMut(&str)) {
        if !self.in_flight {
            return;
        }
        self.in_flight = false;
        if let Err(error) = &check.0 {
            log(&format!("ck upgrade --check: {error}"));
        }
        if self.recheck || self.cache.binaries.as_ref() != Some(&self.binaries()) {
            self.recheck = true;
            self.invalidate(&mut log);
            return;
        }
        self.cache.failed = check.0.is_err();
        if let Ok(result) = check.0 {
            self.cache.result = Some(result);
            self.cache.stale = self.selected_during_check;
        }
        self.save(&mut log);
    }

    pub fn state(&self) -> UpdateState<'_> {
        UpdateState::from_check(Some(0), self.cache.result.as_ref()).unwrap_or(
            if self.cache.failed {
                UpdateState::Failed
            } else {
                UpdateState::Checking
            },
        )
    }

    fn binaries(&self) -> Binaries {
        Binaries::read(&self.ck, &self.menu)
    }

    fn invalidate(&mut self, log: &mut impl FnMut(&str)) {
        if self.cache.result.take().is_some() || self.cache.failed {
            self.cache.failed = false;
            self.save(log);
        }
    }

    fn save(&self, log: &mut impl FnMut(&str)) {
        if let Err(error) = self.file.save(&self.cache) {
            log(&format!("could not write menu-state.json: {error}"));
        }
    }
}

#[must_use = "run the job off the tray thread and return its result to Updates::complete"]
pub struct UpdateJob(());

#[must_use = "return the result to Updates::complete"]
pub struct UpdateResult(Result<Value, String>);

impl UpdateJob {
    pub fn run(self, commands: &Commands) -> UpdateResult {
        match commands.background(Background::UpdateCheck).output() {
            Ok(output) => self.decode(output.status.code(), &output.stdout),
            Err(error) => UpdateResult(Err(error.to_string())),
        }
    }

    fn decode(self, exit: Option<i32>, stdout: &[u8]) -> UpdateResult {
        let check = || {
            if exit != Some(0) {
                return Err(exit.map_or_else(
                    || "no exit code".into(),
                    |code| format!("exited with code {code}"),
                ));
            }
            let mut value: Value =
                serde_json::from_slice(stdout).map_err(|error| error.to_string())?;
            UpdateState::from_check(exit, Some(&value))
                .ok_or_else(|| "missing or invalid updates array".to_owned())?;
            // Do not cache unrelated fields from the upgrade report.
            Ok(json!({"updates": value["updates"].take()}))
        };
        UpdateResult(check())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, time::UNIX_EPOCH};

    const CURRENT: &[u8] = br#"{"updates":[]}"#;
    const AVAILABLE: &[u8] = br#"{"updates":[{"component":"core","target":"ck","to":"1.2.3"}]}"#;
    const OLD_CK: &[u8] = br#"{"message":"upgrade check complete"}"#;

    struct Fixture {
        _dir: tempfile::TempDir,
        menu: PathBuf,
        ck: PathBuf,
        state: PathBuf,
        commands: Commands,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let menu = dir.path().join("ck-menu");
            let commands = Commands::new(&menu).unwrap();
            let ck = commands.ck_path().to_path_buf();
            let state = dir.path().join("menu-state.json");
            for path in [&menu, &ck] {
                fs::write(path, b"binary").unwrap();
            }
            Self {
                _dir: dir,
                menu,
                ck,
                state,
                commands,
            }
        }

        fn load(&self) -> Updates {
            Updates::load(&self.commands, &self.menu, self.state.clone(), no_error)
        }
    }

    fn no_error(error: &str) {
        panic!("{error}");
    }

    fn at(seconds: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(seconds)
    }

    #[test]
    fn checks_at_launch_every_six_hours_and_on_open_after_one_hour() {
        let fixture = Fixture::new();
        let mut updates = fixture.load();
        assert!(matches!(updates.state(), UpdateState::Checking));
        let first = updates.tick(at(100), false, no_error).unwrap();
        assert!(updates.tick(at(101), true, no_error).is_none());
        updates.complete(first.decode(Some(0), CURRENT), no_error);
        assert!(matches!(updates.state(), UpdateState::UpToDate));

        assert!(updates.tick(at(3700), true, no_error).is_none());
        let opened = updates.tick(at(3701), true, no_error).unwrap();
        updates.complete(opened.decode(Some(0), AVAILABLE), no_error);
        assert!(matches!(
            updates.state(),
            UpdateState::CoreAvailable {
                version: "1.2.3",
                ..
            }
        ));

        let mut updates = fixture.load();
        assert!(matches!(
            updates.state(),
            UpdateState::CoreAvailable {
                version: "1.2.3",
                ..
            }
        ));
        assert!(updates.tick(at(25_300), false, no_error).is_none());
        assert!(updates.tick(at(25_301), false, no_error).is_some());
    }

    #[test]
    fn either_binary_changing_size_or_mtime_invalidates_the_result() {
        for (change_menu, change_size) in
            [(true, true), (true, false), (false, true), (false, false)]
        {
            let fixture = Fixture::new();
            let binary = if change_menu {
                &fixture.menu
            } else {
                &fixture.ck
            };
            let mut updates = fixture.load();
            let job = updates.tick(at(100), false, no_error).unwrap();
            updates.complete(job.decode(Some(0), AVAILABLE), no_error);

            let mtime = fs::metadata(binary).unwrap().modified().unwrap();
            if change_size {
                fs::write(binary, b"binary plus bytes").unwrap();
                fs::File::options()
                    .write(true)
                    .open(binary)
                    .unwrap()
                    .set_modified(mtime)
                    .unwrap();
            } else {
                fs::File::options()
                    .write(true)
                    .open(binary)
                    .unwrap()
                    .set_modified(mtime + Duration::from_secs(2))
                    .unwrap();
            }

            let mut restarted = fixture.load();
            assert!(matches!(restarted.state(), UpdateState::Checking));
            assert!(restarted.tick(at(101), false, no_error).is_some());
        }
    }

    #[test]
    fn binary_replaced_during_a_check_discards_the_in_flight_result() {
        let fixture = Fixture::new();
        let mut updates = fixture.load();
        let job = updates.tick(at(100), false, no_error).unwrap();
        fs::write(&fixture.ck, b"new ck binary").unwrap();
        updates.complete(job.decode(Some(0), AVAILABLE), no_error);
        assert!(matches!(updates.state(), UpdateState::Checking));
        assert!(updates.tick(at(101), false, no_error).is_some());
    }

    #[test]
    fn missing_array_or_nonzero_exit_keeps_the_last_success_and_logs() {
        let fixture = Fixture::new();
        let mut updates = fixture.load();
        let old_ck = updates.tick(at(100), false, no_error).unwrap();
        let mut errors = Vec::new();
        updates.complete(old_ck.decode(Some(0), OLD_CK), |e| {
            errors.push(e.to_owned())
        });
        assert!(matches!(updates.state(), UpdateState::Failed));

        let mut updates = fixture.load();
        assert!(matches!(updates.state(), UpdateState::Failed));
        assert!(updates.tick(at(101), false, no_error).is_none());
        let current_ck = updates.tick(at(21_700), false, no_error).unwrap();
        updates.complete(current_ck.decode(Some(0), CURRENT), no_error);
        let old_shape = updates.tick(at(43_300), false, no_error).unwrap();
        updates.complete(old_shape.decode(Some(0), OLD_CK), |e| {
            errors.push(e.to_owned())
        });
        assert!(matches!(updates.state(), UpdateState::UpToDate));
        let failed_exit = updates.tick(at(64_900), false, no_error).unwrap();
        updates.complete(failed_exit.decode(Some(1), AVAILABLE), |e| {
            errors.push(e.to_owned())
        });
        assert!(matches!(updates.state(), UpdateState::UpToDate));
        assert!(matches!(fixture.load().state(), UpdateState::UpToDate));
        assert_eq!(
            errors,
            [
                "ck upgrade --check: missing or invalid updates array",
                "ck upgrade --check: missing or invalid updates array",
                "ck upgrade --check: exited with code 1"
            ]
        );
    }

    #[test]
    fn selecting_update_persists_stale_and_next_open_checks_without_waiting_an_hour() {
        let fixture = Fixture::new();
        let mut updates = fixture.load();
        let job = updates.tick(at(100), false, no_error).unwrap();
        updates.complete(job.decode(Some(0), AVAILABLE), no_error);
        updates.mark_stale(no_error);
        drop(updates);

        let mut restarted = fixture.load();
        assert!(matches!(
            restarted.state(),
            UpdateState::CoreAvailable { .. }
        ));
        assert!(restarted.tick(at(101), false, no_error).is_none());
        let check = restarted.tick(at(102), true, no_error).unwrap();
        restarted.mark_stale(no_error);
        restarted.complete(check.decode(Some(0), AVAILABLE), no_error);
        let check = restarted.tick(at(103), true, no_error).unwrap();
        restarted.complete(check.decode(Some(0), CURRENT), no_error);
        assert!(restarted.tick(at(104), true, no_error).is_none());
    }

    #[test]
    fn writes_keep_login_fields_added_after_load_and_save_both_fingerprints() {
        let fixture = Fixture::new();
        let mut updates = fixture.load();
        fs::write(
            &fixture.state,
            br#"{"login_initialized":true,"login_future":"keep"}"#,
        )
        .unwrap();
        let job = updates.tick(at(100), false, no_error).unwrap();
        updates.complete(job.decode(Some(0), CURRENT), no_error);
        let state: Value = serde_json::from_slice(&fs::read(&fixture.state).unwrap()).unwrap();
        assert_eq!(state["login_initialized"], true);
        assert_eq!(state["login_future"], "keep");
        let check = &state["update_check"];
        assert_eq!(check["last_attempt_unix_ms"], 100_000);
        assert_eq!(check["last_result"]["updates"], json!([]));
        for name in ["ck", "ck_menu"] {
            assert_eq!(check["binaries"][name]["size"], 6);
            assert!(
                check["binaries"][name]["mtime_ns"]
                    .as_str()
                    .unwrap()
                    .parse::<i128>()
                    .unwrap()
                    > 0
            );
        }
    }
}
