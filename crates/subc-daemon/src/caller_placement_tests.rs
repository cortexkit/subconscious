use super::*;
use cortexkit_test_support::ScratchDir;
use std::time::{Duration, Instant};

/// No process has this number, so no test process passes for the service.
const NO_SERVICE: u32 = i32::MAX as u32;

fn wait_for_pid(dir: &ScratchDir, name: &str) -> u32 {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(pid) = std::fs::read_to_string(dir.join(name))
            .ok()
            .and_then(|text| text.trim().parse().ok())
        {
            return pid;
        }
        assert!(Instant::now() < deadline, "{name} never started");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn placed(
    caller: Option<&DiagnosticProcess>,
    service: u32,
    modules: &[ModuleProcess],
    apps: &[ProcessIdentity],
) -> bool {
    Lineage::of(caller, modules).is_none_or(|lineage| lineage.is_a_modules(service, apps))
}

/// Processes that watch for a file and end by themselves once it is there.
struct Processes {
    dir: ScratchDir,
    started: Vec<u32>,
}

impl Processes {
    fn new(label: &str) -> Self {
        Self {
            dir: ScratchDir::new(label),
            started: Vec::new(),
        }
    }

    fn pid(&mut self, name: &str) -> u32 {
        let pid = wait_for_pid(&self.dir, name);
        self.started.push(pid);
        pid
    }

    fn place(&mut self, name: &str, modules: &[ModuleProcess]) -> bool {
        self.place_below(name, NO_SERVICE, modules, &[])
    }

    fn place_below(
        &mut self,
        name: &str,
        service: u32,
        modules: &[ModuleProcess],
        apps: &[ProcessIdentity],
    ) -> bool {
        let caller = DiagnosticProcess::capture(self.pid(name));
        placed(Some(&caller), service, modules, apps)
    }
}

impl Drop for Processes {
    fn drop(&mut self) {
        let _ = std::fs::write(self.dir.join("stop"), b"");
        let deadline = Instant::now() + Duration::from_secs(10);
        while self
            .started
            .iter()
            .any(|pid| subc_os::start_time(*pid).is_some())
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn module(pid: Option<u32>, target: Target) -> ModuleProcess {
    ModuleProcess { pid, target }
}

#[test]
fn a_caller_that_cannot_be_placed_counts_as_a_modules() {
    assert!(placed(None, NO_SERVICE, &[], &[]));
    let gone = DiagnosticProcess::capture(NO_SERVICE);
    assert!(placed(Some(&gone), NO_SERVICE, &[], &[]));
}

#[cfg(unix)]
mod unix {
    use super::*;

    // `module` stands for a module: it starts a child, a program that detached
    // itself, and one that detached itself and opened a terminal of its own.
    // `outside` starts a program at a terminal and a detached one. `service`
    // stands for a service that opened the app. The app started `ck`, and a
    // module that runs a `ck` of its own.
    const PROGRAMS: &str = r#"
import os, pty, sys, time
folder, role = sys.argv[1:3]
if len(sys.argv) > 3:
    with open(os.path.join(sys.argv[3], 'cgroup.procs'), 'w') as procs:
        procs.write(str(os.getpid()))

def live(name):
    path = os.path.join(folder, name)
    with open(path + '.tmp', 'w') as record:
        record.write(str(os.getpid()))
    os.rename(path + '.tmp', path)
    end = time.time() + 120
    while time.time() < end and os.path.isdir(folder) and not os.path.exists(os.path.join(folder, 'stop')):
        time.sleep(0.05)
    os._exit(0)

def detach(name, terminal=False):
    first = os.fork()
    if first == 0:
        os.setsid()
        if os.fork():
            os._exit(0)
        if terminal:
            os.setsid()
            main, other = os.openpty()
            os.close(os.open(os.ttyname(other), os.O_RDWR))
            import fcntl, termios
            fcntl.ioctl(other, termios.TIOCSCTTY, 0)
        live(name)
    os.waitpid(first, 0)

if role == 'module':
    if os.fork() == 0:
        live('child')
    detach('detached')
    detach('detached-terminal', True)
    live('module')
elif role == 'service':
    if os.fork() == 0:
        if os.fork() == 0:
            live('ck')
        if os.fork() == 0:
            if os.fork() == 0:
                live('module-ck')
            live('module')
        live('app')
    live('service')
else:
    detach('outside-detached')
    child, terminal = pty.fork()
    if child == 0:
        live('outside-terminal')
    live('outside')
"#;

    fn start(processes: &Processes, role: &str, cgroup: Option<&std::path::Path>) {
        let mut args: Vec<std::ffi::OsString> = vec![
            "-c".into(),
            PROGRAMS.into(),
            processes.dir.to_path_buf().into(),
            role.into(),
        ];
        args.extend(cgroup.map(|path| path.into()));
        // On macOS this program answers for itself, as a module does.
        subc_os::spawn_detached(std::path::Path::new("/usr/bin/python3"), &args).unwrap();
    }

    fn no_container() -> Target {
        Target::Unavailable("unsupported_platform")
    }

    #[test]
    fn a_child_and_a_detached_grandchild_belong_to_the_module() {
        let mut processes = Processes::new("caller-placement-module");
        start(&processes, "module", None);
        let pid = processes.pid("module");
        let modules = [module(Some(pid), no_container())];
        assert!(processes.place("module", &modules));
        assert!(processes.place("child", &modules));
        assert!(processes.place("detached", &modules));
        let detached = processes.pid("detached");
        assert_ne!(
            subc_os::parent_pid(detached),
            Some(pid),
            "it left its parent"
        );
        #[cfg(target_os = "macos")]
        {
            assert_eq!(
                subc_os::person_session::responsible_pid(detached),
                Some(pid),
                "macOS still names the module"
            );
            assert!(
                processes.place("detached-terminal", &modules),
                "a terminal of its own doesn't make it a person's"
            );
        }
    }

    #[test]
    fn only_a_program_at_a_terminal_is_a_persons() {
        let mut processes = Processes::new("caller-placement-outside");
        start(&processes, "outside", None);
        start(&processes, "module", None);
        let modules = [module(Some(processes.pid("module")), no_container())];
        assert!(!processes.place("outside-terminal", &modules));
        assert!(
            processes.place("outside-detached", &modules),
            "its chain ends at init without a terminal or a login"
        );
    }

    #[test]
    fn what_the_service_starts_itself_is_no_persons_program() {
        let mut processes = Processes::new("caller-placement-service");
        start(&processes, "outside", None);
        let service = processes.pid("outside");
        assert!(processes.place_below("outside-terminal", service, &[], &[]));
    }

    #[test]
    fn what_the_app_starts_is_a_persons_even_if_the_service_opened_the_app() {
        let mut processes = Processes::new("caller-placement-app");
        start(&processes, "service", None);
        let service = processes.pid("service");
        let app = processes.pid("app");
        assert_eq!(subc_os::parent_pid(app), Some(service));
        let app = ProcessIdentity::of(&DiagnosticProcess::capture(app)).unwrap();
        assert!(!processes.place_below("ck", service, &[], &[app]));
        assert!(!processes.place_below("app", service, &[], &[app]));
        for service in [service, NO_SERVICE] {
            assert!(
                processes.place_below("ck", service, &[], &[]),
                "the service doesn't recognise this app"
            );
        }
        let earlier = ProcessIdentity {
            start: app.start.map(|start| start - 1),
            ..app
        };
        assert!(
            processes.place_below("ck", service, &[], &[earlier]),
            "the recognised app has ended and its number is in use again"
        );
        let modules = [module(Some(processes.pid("module")), no_container())];
        for name in ["module", "module-ck"] {
            assert!(
                processes.place_below(name, service, &modules, &[app]),
                "{name}: the module is nearer than the app"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_names_the_app_for_a_program_that_left_its_parents() {
        let mut processes = Processes::new("caller-placement-responsible");
        start(&processes, "module", None);
        let app = DiagnosticProcess::capture(processes.pid("module"));
        let app = ProcessIdentity::of(&app).unwrap();
        assert!(!processes.place_below("detached", NO_SERVICE, &[], &[app]));
        assert!(processes.place_below("detached", NO_SERVICE, &[], &[]));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_control_group_holds_what_left_its_parents_and_opened_a_terminal() {
        let group = std::path::PathBuf::from(format!(
            "/sys/fs/cgroup/subc-caller-placement-{}",
            std::process::id()
        ));
        if let Err(error) = std::fs::create_dir(&group) {
            assert!(
                std::env::var_os("SUBC_REQUIRE_CGROUP_TEST").is_none(),
                "required cgroup test cannot execute: {error}"
            );
            eprintln!(
                "SKIP a_control_group_holds_what_left_its_parents_and_opened_a_terminal: {error}"
            );
            return;
        }
        {
            let mut processes = Processes::new("caller-placement-cgroup");
            start(&processes, "module", Some(&group));
            start(&processes, "outside", None);
            processes.pid("module");
            // Without the module's number only its group can place them.
            let modules = [module(None, Target::Cgroup(group.clone()))];
            for name in ["child", "detached", "detached-terminal"] {
                assert!(processes.place(name, &modules), "{name}");
            }
            assert!(!processes.place("outside-terminal", &modules));
            assert!(
                !processes.place("detached-terminal", &[]),
                "it is the group that places it"
            );
        }
        let _ = std::fs::remove_dir(&group);
    }
}

#[cfg(windows)]
mod windows {
    use super::*;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

    fn program(dir: &std::path::Path, role: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--ignored",
                "--exact",
                "caller_placement::tests::windows::program_of_a_placement_test",
            ])
            .env("SUBC_PLACEMENT_DIR", dir)
            .env("SUBC_PLACEMENT_ROLE", role)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    #[test]
    #[ignore = "started by a_job_holds_a_child_and_a_detached_process"]
    fn program_of_a_placement_test() {
        let Some(dir) = std::env::var_os("SUBC_PLACEMENT_DIR").map(std::path::PathBuf::from) else {
            return;
        };
        let role = std::env::var("SUBC_PLACEMENT_ROLE").unwrap();
        let mut children = Vec::new();
        if role == "module" {
            children.push(program(&dir, "child").spawn().unwrap());
            children.push(
                program(&dir, "detached")
                    .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
                    .spawn()
                    .unwrap(),
            );
        }
        std::fs::write(
            dir.join(format!("{role}.tmp")),
            std::process::id().to_string(),
        )
        .unwrap();
        std::fs::rename(dir.join(format!("{role}.tmp")), dir.join(&role)).unwrap();
        let end = Instant::now() + Duration::from_secs(120);
        while Instant::now() < end && dir.is_dir() && !dir.join("stop").exists() {
            std::thread::sleep(Duration::from_millis(50));
        }
        for mut child in children {
            let _ = child.wait();
        }
    }

    #[test]
    fn a_job_holds_a_child_and_a_detached_process() {
        let mut processes = Processes::new("caller-placement-job");
        let job = subc_jobobject::JobObject::new().unwrap();
        let mut command = program(&processes.dir, "module");
        subc_jobobject::suspend_on_create(&mut command);
        let mut child = command.spawn().unwrap();
        job.assign(&child).unwrap();
        subc_jobobject::resume_main_thread(child.id()).unwrap();
        let mut outside = program(&processes.dir, "outside").spawn().unwrap();
        let job = std::sync::Arc::new(std::sync::Mutex::new(job));
        let modules = [module(None, Target::Job(std::sync::Arc::downgrade(&job)))];
        for name in ["module", "child", "detached"] {
            assert!(processes.place(name, &modules), "{name}");
        }
        assert!(!processes.place("outside", &modules));
        drop(processes);
        child.wait().unwrap();
        outside.wait().unwrap();
    }
}
