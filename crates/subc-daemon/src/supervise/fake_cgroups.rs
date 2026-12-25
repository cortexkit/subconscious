//! Ordinary folders that stand in for a delegated cgroup, for tests on
//! machines where a test can't make one. The kernel's part is played by a
//! thread: a "1" in a folder's `cgroup.kill` kills the processes the test put
//! in, and removes the folder. Whatever the daemon starts in such a folder
//! counts as a member of it, but only the daemon itself ends that process.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use cortexkit_test_support::ScratchDir;

#[derive(Default)]
struct Folder {
    members: Vec<subc_os::Process>,
    left: BTreeSet<u32>,
}

static FOLDERS: Mutex<BTreeMap<PathBuf, Folder>> = Mutex::new(BTreeMap::new());
static ROOTS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

pub(crate) struct FakeCgroups {
    root: ScratchDir,
    pub(crate) placement: subc_cgroup::Placement,
    stop: Arc<AtomicBool>,
    kernel: Option<std::thread::JoinHandle<()>>,
}

impl FakeCgroups {
    pub(crate) fn new(label: &str) -> Self {
        let root = ScratchDir::new(label);
        fs::write(root.join("cgroup.procs"), "").unwrap();
        let placement = subc_cgroup::prepare_at(&root).unwrap().unwrap();
        ROOTS.lock().unwrap().push(root.path().to_owned());
        let stop = Arc::new(AtomicBool::new(false));
        let kernel = std::thread::spawn({
            let (stop, root) = (stop.clone(), root.path().to_owned());
            move || {
                while !stop.load(Ordering::Acquire) {
                    kill_requested(&root);
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        });
        Self {
            root,
            placement,
            stop,
            kernel: Some(kernel),
        }
    }

    /// Make the cgroup of this name with these processes in it.
    pub(crate) fn populate(&self, name: &str, pids: &[u32]) -> PathBuf {
        let path = self.placement.module_path(name).unwrap();
        entered(&path);
        join(&path, pids);
        path
    }
}

impl Drop for FakeCgroups {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.kernel.take().unwrap().join();
        let root = self.root.path();
        ROOTS.lock().unwrap().retain(|known| known != root);
        FOLDERS
            .lock()
            .unwrap()
            .retain(|path, _| !path.starts_with(root));
    }
}

fn kill_requested(root: &Path) {
    let mut folders = FOLDERS.lock().unwrap();
    let killed: Vec<_> = folders
        .keys()
        .filter(|path| path.starts_with(root))
        .filter(|path| fs::read(path.join("cgroup.kill")).is_ok_and(|text| text == b"1"))
        .cloned()
        .collect();
    for path in killed {
        for member in folders.remove(&path).unwrap().members {
            let _ = member.signal(subc_os::Signal::Kill);
        }
        fs::remove_dir_all(path).unwrap();
    }
}

/// Called where the daemon is about to place a process: a new folder below a
/// fake root gets the files that the kernel would make.
pub(crate) fn entered(path: &Path) {
    if !ROOTS
        .lock()
        .unwrap()
        .iter()
        .any(|root| path.starts_with(root))
    {
        return;
    }
    let mut folders = FOLDERS.lock().unwrap();
    if !folders.contains_key(path) {
        fs::write(path.join("cgroup.procs"), "").unwrap();
        fs::write(path.join("cgroup.events"), "populated 1\n").unwrap();
        fs::write(path.join("cgroup.kill"), "0").unwrap();
        folders.insert(path.to_owned(), Folder::default());
    }
}

pub(crate) fn join(path: &Path, pids: &[u32]) {
    let members = pids
        .iter()
        .map(|pid| subc_os::Process::open(*pid).unwrap().unwrap());
    FOLDERS
        .lock()
        .unwrap()
        .get_mut(path)
        .unwrap()
        .members
        .extend(members);
}

/// Move a process out of the cgroup, as only root can.
pub(crate) fn leave(path: &Path, pid: u32) {
    let mut folders = FOLDERS.lock().unwrap();
    folders.get_mut(path).unwrap().left.insert(pid);
}

pub(crate) fn come_back(path: &Path, pid: u32) {
    let mut folders = FOLDERS.lock().unwrap();
    folders.get_mut(path).unwrap().left.remove(&pid);
}

/// `None` for a folder that isn't a fake one.
pub(super) fn is_member(pid: u32, path: &Path) -> Option<bool> {
    if let Some(folder) = FOLDERS.lock().unwrap().get(path) {
        return Some(!folder.left.contains(&pid));
    }
    ROOTS
        .lock()
        .unwrap()
        .iter()
        .any(|root| path.starts_with(root))
        .then_some(false)
}
