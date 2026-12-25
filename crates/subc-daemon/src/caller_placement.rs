//! Whether a local caller is a process of a supervised module, judged from what
//! the operating system says about it and never from its request.
//!
//! This only chooses how a person is asked. It protects nothing by itself: a
//! change of the settings counts after an approval in either case. So whatever
//! can't be placed counts as a module's, which leads to a card and not to a
//! question in the middle of the person's work.
//!
//! The Alfonso app starts `ck` for the person who sits in front of it. Such a
//! `ck` has neither a terminal nor a login session above it, so the app's own
//! processes have to be known here. Whoever uses this module supplies them,
//! because recognising the app takes a check of its live connection.

use crate::subtree_resources::Target;
use subc_os::local_peer::DiagnosticProcess;

/// A module's process, and the kernel container that holds what it started.
pub(crate) struct ModuleProcess {
    pub(crate) pid: Option<u32>,
    pub(crate) target: Target,
}

/// How often a container that is in use right now is looked at again.
const CONTAINER_TRIES: usize = 20;
#[cfg(unix)]
const LONGEST_CHAIN: usize = 256;

/// One process, and not a later one with the same number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ProcessIdentity {
    pid: u32,
    start: Option<u64>,
}

impl ProcessIdentity {
    fn now(pid: u32) -> Self {
        Self {
            pid,
            start: subc_os::start_time(pid),
        }
    }

    /// None if it can't be told from a later process with the same number.
    pub(crate) fn of(process: &DiagnosticProcess) -> Option<Self> {
        Some(Self {
            pid: process.pid(),
            start: Some(process.start_time()?),
        })
    }
}

/// Where the way up from the caller ends.
enum End {
    /// The next process up is a module's.
    Module,
    /// The next process up is the first one of the system.
    #[cfg(unix)]
    Init,
    /// The next process up can't be read or has ended.
    #[cfg(unix)]
    Broken,
    /// Windows knows a module's processes by their job, so the way needn't lead
    /// anywhere.
    #[cfg(windows)]
    Elsewhere,
}

/// The caller and the processes above it, up to the first one of a module.
pub(crate) struct Lineage {
    caller: DiagnosticProcess,
    links: Vec<ProcessIdentity>,
    end: End,
    /// Whom macOS holds responsible for the caller.
    responsible: Option<ProcessIdentity>,
}

impl Lineage {
    /// None for a process of a module, and for one that can't be read. Walks
    /// process tables, so it must run off async workers.
    pub(crate) fn of(
        caller: Option<&DiagnosticProcess>,
        modules: &[ModuleProcess],
    ) -> Option<Self> {
        // The program must be the one that connected for the whole look: a
        // number that another program took over in between says nothing.
        let caller = caller.filter(|caller| caller.executable().is_some())?;
        let is_module = |pid: u32| modules.iter().any(|module| module.pid == Some(pid));
        if is_module(caller.pid()) || in_a_container(caller.pid(), modules) {
            return None;
        }
        #[cfg(target_os = "macos")]
        let responsible =
            subc_os::person_session::responsible_pid(caller.pid()).map(ProcessIdentity::now);
        #[cfg(not(target_os = "macos"))]
        let responsible = None::<ProcessIdentity>;
        if responsible.is_some_and(|process| is_module(process.pid)) {
            return None;
        }
        let (links, end) = links(caller.pid(), &is_module);
        Some(Self {
            caller: caller.clone(),
            links,
            end,
            responsible,
        })
    }

    /// Whether `process` can decide where the caller belongs.
    pub(crate) fn includes(&self, process: &ProcessIdentity) -> bool {
        self.links.contains(process) || self.responsible.as_ref() == Some(process)
    }

    /// Whether the caller belongs to a module, or to the service itself, whose
    /// process number is `service`. `apps` are the processes of the Alfonso app
    /// that the service recognises. Whichever of all these is nearest above the
    /// caller decides.
    pub(crate) fn is_a_modules(&self, service: u32, apps: &[ProcessIdentity]) -> bool {
        self.placed(service, apps) || self.caller.executable().is_none()
    }

    fn placed(&self, service: u32, apps: &[ProcessIdentity]) -> bool {
        for link in &self.links {
            if apps.contains(link) {
                return false;
            }
            if link.pid == service {
                return true;
            }
        }
        if matches!(self.end, End::Module) {
            return true;
        }
        // A program that left its parents still has someone who answers for it.
        if let Some(responsible) = &self.responsible {
            if apps.contains(responsible) {
                return false;
            }
            if responsible.pid == service {
                return true;
            }
        }
        match self.end {
            End::Module => true,
            // A program that detached itself also ends here. Only a terminal or
            // a login on the way tells a person's program from it.
            #[cfg(unix)]
            End::Init => !self.links.iter().any(|link| in_a_persons_session(link.pid)),
            #[cfg(unix)]
            End::Broken => true,
            #[cfg(windows)]
            End::Elsewhere => false,
        }
    }
}

/// A process keeps its container when it detaches itself, on Linux the control
/// group and on Windows the job.
fn in_a_container(pid: u32, modules: &[ModuleProcess]) -> bool {
    if !modules.iter().any(|module| module.target.has_container()) {
        return false;
    }
    let Ok(Some(process)) = subc_os::Process::open(pid) else {
        return true;
    };
    let Some(start) = subc_os::start_time(pid) else {
        return true;
    };
    modules
        .iter()
        .filter(|module| module.target.has_container())
        .any(|module| {
            for _ in 0..CONTAINER_TRIES {
                if let Some(contained) = module.target.contains_identity(pid, start, &process) {
                    return contained;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            // A container that has just gone holds nobody.
            module.target.counter_identity().is_some()
        })
}

#[cfg(windows)]
fn links(caller: u32, is_module: &dyn Fn(u32) -> bool) -> (Vec<ProcessIdentity>, End) {
    let caller = ProcessIdentity::now(caller);
    let mut links = vec![caller];
    if let Some(parent) = subc_os::parent_pid(caller.pid).map(ProcessIdentity::now) {
        if is_module(parent.pid) {
            return (links, End::Module);
        }
        // A Windows process keeps the number of a parent that has ended, and
        // that number can be in use again.
        if parent.start <= caller.start {
            links.push(parent);
        }
    }
    (links, End::Elsewhere)
}

#[cfg(unix)]
fn links(caller: u32, is_module: &dyn Fn(u32) -> bool) -> (Vec<ProcessIdentity>, End) {
    let mut link = ProcessIdentity::now(caller);
    let mut links = vec![link];
    for _ in 0..LONGEST_CHAIN {
        let Some(parent) = subc_os::parent_pid(link.pid) else {
            return (links, End::Broken);
        };
        if parent <= 1 {
            return (links, End::Init);
        }
        if is_module(parent) {
            return (links, End::Module);
        }
        let parent = ProcessIdentity::now(parent);
        // The parent can have ended since, and its number can be in use again.
        if parent.start > link.start {
            return (links, End::Broken);
        }
        links.push(parent);
        link = parent;
    }
    (links, End::Broken)
}

#[cfg(unix)]
fn in_a_persons_session(pid: u32) -> bool {
    use subc_os::person_session;
    if person_session::has_terminal(pid) == Some(true) {
        return true;
    }
    #[cfg(target_os = "linux")]
    if let Some(scope) = person_session::login_scope(pid) {
        // Of a service that somebody started by hand, the modules are in the
        // same login session as the service.
        return person_session::login_scope(std::process::id()) != Some(scope);
    }
    false
}

#[cfg(test)]
#[path = "caller_placement_tests.rs"]
mod tests;
