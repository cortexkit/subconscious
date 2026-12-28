use super::*;
use cortexkit_test_support::ScratchDir;

fn zsh(fixture: &ScratchDir, body: &[u8]) -> PathBuf {
    let shell = fixture.join("zsh");
    crate::setup::test_exec::write_executable(&shell, body);
    shell
}

#[test]
fn zsh_report_overrides_inherited_zdotdir() {
    let fixture = ScratchDir::new("handoff-zsh");
    let from_env = fixture.join("from-env");
    let shell = zsh(
        &fixture,
        b"#!/bin/sh\n[ \"$1\" = '-c' ] || exit 1\nprintf 'startup noise\\nck-profile:/from-startup/.zshrc\\n'\n",
    );
    assert_eq!(
        select(
            fixture.path(),
            Some(&shell),
            Some(from_env.as_os_str()),
            None
        ),
        (PathBuf::from("/from-startup/.zshrc"), "posix")
    );
}

#[test]
fn unusable_zsh_answers_fall_back_to_environment_then_home() {
    let fixture = ScratchDir::new("handoff-zsh-fallback");
    let from_env = fixture.join("from-env");
    let shell = zsh(
        &fixture,
        b"#!/bin/sh\nprintf 'ck-profile:relative/.zshrc\\n'\n",
    );
    assert_eq!(
        select(
            fixture.path(),
            Some(&shell),
            Some(from_env.as_os_str()),
            None
        ),
        (from_env.join(".zshrc"), "posix")
    );
    assert_eq!(
        select(fixture.path(), Some(Path::new("zsh")), None, None),
        (fixture.join(".zshrc"), "posix")
    );
}

#[test]
fn zsh_probe_does_not_wait_for_stuck_startup() {
    let fixture = ScratchDir::new("handoff-zsh-timeout");
    let shell = zsh(&fixture, b"#!/bin/sh\nexec /bin/sleep 20\n");
    assert_eq!(
        probe_zsh(&shell, Duration::from_millis(50))
            .unwrap_err()
            .kind(),
        io::ErrorKind::TimedOut
    );
}

#[test]
fn fish_uses_its_config_home_or_the_default() {
    let fixture = ScratchDir::new("handoff-fish");
    let fish = Some(Path::new("/usr/bin/fish"));
    let config = fixture.join("xdg");
    assert_eq!(
        select(fixture.path(), fish, None, Some(config.as_os_str())),
        (config.join("fish/config.fish"), "fish")
    );
    assert_eq!(
        select(fixture.path(), fish, None, Some(OsStr::new(""))),
        (fixture.join(".config/fish/config.fish"), "fish")
    );
}

#[cfg(target_os = "macos")]
#[test]
fn macos_bash_keeps_an_existing_profile_and_respects_login_precedence() {
    let fixture = ScratchDir::new("handoff-bash-macos");
    let choose = || select(fixture.path(), Some(Path::new("/bin/bash")), None, None).0;
    assert_eq!(choose(), fixture.join(".bash_profile"));
    for name in [".profile", ".bash_login", ".bash_profile"] {
        let existing = fixture.join(name);
        fs::write(&existing, b"# my settings\n").unwrap();
        assert_eq!(choose(), existing);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn linux_bash_prefers_bashrc_even_with_a_login_profile() {
    let fixture = ScratchDir::new("handoff-bash-linux");
    fs::write(fixture.join(".profile"), b"# my settings\n").unwrap();
    assert_eq!(
        select(fixture.path(), None, None, None),
        (fixture.join(".bashrc"), "posix")
    );
}
