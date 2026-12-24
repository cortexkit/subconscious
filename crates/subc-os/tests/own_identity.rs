//! Runs this test program again as a child, which counts as this program's doing
//! until it makes itself answer.
#![cfg(target_os = "macos")]

use std::process::Command;

const CHILD: &str = "SUBC_OS_TEST_OWN_IDENTITY";

fn responsible(pid: libc::pid_t) -> libc::pid_t {
    // SAFETY: a fixed name in libSystem with the type `int(pid_t)`.
    #[allow(unsafe_code)]
    unsafe {
        let address = libc::dlsym(
            libc::RTLD_DEFAULT,
            c"responsibility_get_pid_responsible_for_pid".as_ptr(),
        );
        assert!(!address.is_null());
        let responsible: unsafe extern "C" fn(libc::pid_t) -> libc::pid_t =
            std::mem::transmute(address);
        responsible(pid)
    }
}

#[test]
fn a_child_answers_for_itself_after_it_asked_to() {
    // Under its own identity, a program on another disk makes macOS ask the person.
    assert!(
        !std::env::current_exe().unwrap().starts_with("/Volumes"),
        "run this test from a target directory on the internal disk"
    );
    let own = std::process::id() as libc::pid_t;
    if std::env::var_os(CHILD).is_some() {
        eprintln!("pid {own}, itself: {}", responsible(own) == own);
        subc_os::answer_for_itself().unwrap();
        eprintln!("still {own}, itself: {}", responsible(own) == own);
        return;
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "a_child_answers_for_itself_after_it_asked_to",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&output.stderr);
    let mut lines = said.lines().filter(|line| line.contains("itself: "));
    let first = lines.next().unwrap();
    let pid = first
        .strip_prefix("pid ")
        .unwrap()
        .strip_suffix(", itself: false")
        .unwrap();
    assert_eq!(lines.next(), Some(&*format!("pid {pid}, itself: true")));
    assert_eq!(lines.next(), Some(&*format!("still {pid}, itself: true")));
    assert_eq!(lines.next(), None);
}
