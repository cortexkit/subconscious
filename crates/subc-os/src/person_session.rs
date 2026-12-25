//! Signs that a process was started by a person who is at a terminal or logged
//! in, and on macOS who answers for it. For choosing how to ask a person, never
//! for allowing anything: a program can open a terminal of its own.

/// Whether the process has a controlling terminal. `None` if it can't be read,
/// for example because the process has ended or belongs to another account.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn has_terminal(pid: u32) -> Option<bool> {
    #[cfg(target_os = "linux")]
    return terminal_from_stat(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?);
    #[cfg(target_os = "macos")]
    return crate::macos::has_controlling_terminal(pid);
}

/// Field 7 (`tty_nr`) of `/proc/<pid>/stat`, counted from the end of the
/// command name, which may contain spaces and parentheses.
#[cfg(any(test, target_os = "linux"))]
fn terminal_from_stat(stat: &str) -> Option<bool> {
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    if matches!(fields.next()?, "Z" | "X" | "x") {
        return None;
    }
    Some(fields.nth(3)?.parse::<i64>().ok()? != 0)
}

/// The login session of systemd that the process is in, such as
/// `session-3.scope`. Programs of the person's service manager are in none.
#[cfg(target_os = "linux")]
pub fn login_scope(pid: u32) -> Option<String> {
    login_scope_from_groups(&std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?)
}

#[cfg(any(test, target_os = "linux"))]
fn login_scope_from_groups(groups: &str) -> Option<String> {
    groups
        .lines()
        .filter_map(|line| line.splitn(3, ':').nth(2))
        .flat_map(|path| path.split('/'))
        .find(|name| name.starts_with("session-") && name.ends_with(".scope"))
        .map(str::to_owned)
}

/// The process that macOS holds responsible for what `pid` does: the app or
/// service it was started from, also after its own parent has ended. `None` if
/// macOS doesn't say.
#[cfg(target_os = "macos")]
pub fn responsible_pid(pid: u32) -> Option<u32> {
    // SAFETY: a fixed name is looked up in libSystem, which stays loaded, and the
    // function takes and returns a process number.
    #[allow(unsafe_code)]
    let responsible = unsafe {
        let address = libc::dlsym(
            libc::RTLD_DEFAULT,
            c"responsibility_get_pid_responsible_for_pid".as_ptr(),
        );
        if address.is_null() {
            return None;
        }
        let responsible: unsafe extern "C" fn(libc::pid_t) -> libc::pid_t =
            std::mem::transmute(address);
        responsible(libc::pid_t::try_from(pid).ok()?)
    };
    u32::try_from(responsible).ok().filter(|pid| *pid > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_field_is_counted_after_the_command_name() {
        let stat = |tty: &str, state: &str| format!("12 (a ) b) {state} 1 12 12 {tty} 12 0 0");
        assert_eq!(terminal_from_stat(&stat("34817", "S")), Some(true));
        assert_eq!(terminal_from_stat(&stat("0", "S")), Some(false));
        assert_eq!(terminal_from_stat(&stat("34817", "Z")), None);
        assert_eq!(terminal_from_stat("12 (a"), None);
    }

    #[test]
    fn login_scope_is_not_a_service_managers_program() {
        assert_eq!(
            login_scope_from_groups("0::/user.slice/user-1000.slice/session-3.scope\n").as_deref(),
            Some("session-3.scope")
        );
        assert_eq!(
            login_scope_from_groups(
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/subc.service\n"
            ),
            None
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_names_who_answers_for_this_process() {
        assert!(responsible_pid(std::process::id()).is_some());
    }
}
