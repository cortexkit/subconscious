use super::CapturedPeer;
use crate::{local_peer::pidfd_alive, pinned_process::PinnedProcess};
use std::{fs, net::SocketAddr, os::unix::fs::MetadataExt};

pub(super) fn socket(peer: &CapturedPeer) -> Option<bool> {
    let peer = peer.linux_socket_peer()?;
    let (pidfd, started) = peer.process_handle()?;
    if started.is_some() && !peer.handle_unsupported() {
        return None;
    }
    let pidfd = pidfd.try_clone_to_owned().ok()?;
    let pid = peer.pid();
    if !pidfd_alive(&pidfd) || started.is_some_and(|start| crate::start_time(pid) != Some(start)) {
        return None;
    }
    let outcome = inspect(pid);
    // procfs reads use a numeric PID; once the original exits that number may
    // point elsewhere. Discard all reads unless its handle is still live.
    pidfd_alive(&pidfd).then_some(outcome).flatten()
}

pub(super) fn loopback(local: SocketAddr, peer: SocketAddr) -> Option<bool> {
    let process = PinnedProcess::of_loopback_peer(local, peer)?;
    let outcome = inspect(process.pid());
    pidfd_alive(&process.try_clone_pidfd().ok()?)
        .then_some(outcome)
        .flatten()
}

fn inspect(pid: u32) -> Option<bool> {
    let dir = format!("/proc/{pid}");
    let nnp = fs::read_to_string(format!("{dir}/status"))
        .ok()
        .and_then(|status| no_new_privs(&status));
    // Landlock can confine a command without putting it in a new namespace.
    if nnp == Some(true) {
        return Some(true);
    }
    let cgroup = fs::read_to_string(format!("{dir}/cgroup"))
        .ok()
        .and_then(|groups| command_cgroup(&groups));
    if cgroup == Some(true) {
        return Some(true);
    }
    let user = different_namespace(&dir, "user");
    let mount = different_namespace(&dir, "mnt");
    if user == Some(true) || mount == Some(true) {
        return Some(true);
    }
    // An unreadable signal must not turn into evidence that there is no sandbox.
    (nnp == Some(false) && cgroup == Some(false) && user == Some(false) && mount == Some(false))
        .then_some(false)
}

fn different_namespace(dir: &str, namespace: &str) -> Option<bool> {
    let own = fs::metadata(format!("/proc/self/ns/{namespace}")).ok()?;
    let other = fs::metadata(format!("{dir}/ns/{namespace}")).ok()?;
    Some((own.dev(), own.ino()) != (other.dev(), other.ino()))
}

fn no_new_privs(status: &str) -> Option<bool> {
    match status
        .lines()
        .find_map(|line| line.strip_prefix("NoNewPrivs:"))?
        .trim()
    {
        "0" => Some(false),
        "1" => Some(true),
        _ => None,
    }
}

fn command_cgroup(groups: &str) -> Option<bool> {
    let mut saw_line = false;
    let mut valid = true;
    for line in groups.lines() {
        saw_line = true;
        // The third field is the whole cgroup path; colons can be part of it.
        let path = line.splitn(3, ':').nth(2);
        if let Some(path) = path.filter(|path| path.starts_with('/')) {
            if path.split('/').any(|component| component == "aft.slice") {
                return Some(true);
            }
        } else {
            valid = false;
        }
    }
    (saw_line && valid).then_some(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confinement_cgroup_needs_an_exact_path_component() {
        assert_eq!(
            command_cgroup("0::/user.slice/aft.slice/command.scope\n"),
            Some(true)
        );
        assert_eq!(
            command_cgroup("3:cpu:/aft.slice\n0::/user.slice\n"),
            Some(true)
        );
        assert_eq!(
            command_cgroup("0::/user.slice/not-aft.slice/aft.slice-backup\n"),
            Some(false)
        );
        assert_eq!(command_cgroup("0:aft.slice:/\n"), Some(false));
        assert_eq!(command_cgroup("bad\n"), None);
    }
}
