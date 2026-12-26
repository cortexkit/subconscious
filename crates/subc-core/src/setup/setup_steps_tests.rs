use super::*;
use serde_json::{json, Value};

const UBUNTU_24: &str = "PRETTY_NAME=\"Ubuntu 24.04.1 LTS\"\nNAME=\"Ubuntu\"\nVERSION_ID=\"24.04\"\nID=ubuntu\nID_LIKE=debian\nUBUNTU_CODENAME=noble\n";
const UBUNTU_22: &str =
    "NAME=\"Ubuntu\"\nVERSION_ID=\"22.04\"\nID=ubuntu\nID_LIKE=debian\nUBUNTU_CODENAME=jammy\n";
const DEBIAN: &str = "NAME=\"Debian GNU/Linux\"\nVERSION_ID=\"12\"\nID=debian\n";
const FEDORA: &str = "NAME=\"Fedora Linux\"\nID=fedora\nVERSION_ID=43\n";
const ROCKY: &str =
    "NAME=\"Rocky Linux\"\nID=\"rocky\"\nID_LIKE=\"rhel centos fedora\"\nVERSION_ID=\"9.4\"\n";
const MINT: &str = "NAME=\"Linux Mint\"\nVERSION_ID=\"22\"\nID=linuxmint\nID_LIKE=\"ubuntu debian\"\nUBUNTU_CODENAME=noble\n";
const OLD_MINT: &str = "NAME=\"Linux Mint\"\nVERSION_ID=\"21.3\"\nID=linuxmint\nID_LIKE=\"ubuntu debian\"\nUBUNTU_CODENAME=jammy\n";
const ARCH: &str = "NAME=\"Arch Linux\"\nID=arch\n";

/// The module's own samples, one finding each.
const SAMPLES: [&str; 3] = [
    include_str!("../../tests/fixtures/doctor-setup-step/ubuntu-24.04.json"),
    include_str!("../../tests/fixtures/doctor-setup-step/debian-12.json"),
    include_str!("../../tests/fixtures/doctor-setup-step/fedora.json"),
];

/// The module's answer with one finding. The samples leave out the members that
/// have nothing to do with the step.
fn answer(finding: Value) -> Result<CheckOutput, cortexkit_doctor::DecodeError> {
    let mut whole = json!({
        "id": "sandbox.bubblewrap_unavailable",
        "severity": "warning",
        "summary": "Commands are not kept within their limits",
        "evidence": [],
        "fix": {"class": "none", "needs_stop": false},
    });
    for (name, value) in finding.as_object().unwrap() {
        // Which module it is, a program says by being that module's program.
        if name != "module" {
            whole[name] = value.clone();
        }
    }
    let answer = json!({"schema": "ck.doctor-check/v1", "findings": [whole]});
    CheckOutput::decode(format!("{answer}\n").as_bytes())
}

fn needed_for(finding: Value, os_release: &str) -> Option<Needed> {
    needed(
        MODULE,
        asked_for(&answer(finding).unwrap()),
        system(os_release)?,
    )
}

#[test]
fn each_system_gets_its_packages_and_only_a_newer_ubuntu_the_rule() {
    let with_rule: &[&str] = &["bubblewrap", "apparmor-profiles"];
    let without: &[&str] = &["bubblewrap"];
    let (apt, dnf) = (PackageManager::Apt, PackageManager::Dnf);
    for sample in SAMPLES {
        let sample: Value = serde_json::from_str(sample).unwrap();
        for (os_release, manager, packages, name) in [
            (UBUNTU_24, apt, with_rule, Some("Ubuntu")),
            (UBUNTU_22, apt, without, Some("Ubuntu")),
            (DEBIAN, apt, without, Some("Debian")),
            (FEDORA, dnf, without, Some("Fedora")),
            (ROCKY, dnf, without, None),
            (MINT, apt, with_rule, None),
            (OLD_MINT, apt, without, None),
        ] {
            let needed = needed_for(sample.clone(), os_release).expect(os_release);
            assert_eq!(needed.finding, "sandbox.bubblewrap_unavailable");
            assert_eq!(needed.system_name, name);
            assert_eq!(needed.step.manager, manager, "{os_release}");
            assert_eq!(needed.step.packages, packages, "{os_release}");
            assert_eq!(needed.step.has_rule(), packages == with_rule);
        }
    }
}

#[test]
fn an_unknown_system_gets_no_offer() {
    let sample: Value = serde_json::from_str(SAMPLES[0]).unwrap();
    for os_release in [
        ARCH,
        "",
        "NAME=\"openSUSE Leap\"\nID=\"opensuse-leap\"\nID_LIKE=\"suse opensuse\"\n",
        // Which Ubuntu it is made from decides whether the rule is needed.
        "ID=other\nID_LIKE=\"ubuntu debian\"\nVERSION_ID=9\n",
        "ID=ubuntu\n",
    ] {
        assert_eq!(needed_for(sample.clone(), os_release), None, "{os_release}");
    }
}

#[test]
fn only_an_id_from_the_table_is_offered() {
    let finding = |step: Value| json!({"setup_step": step});
    let unknown = finding(json!({"id": "aft.something_else"}));
    assert_eq!(needed_for(unknown, UBUNTU_24), None);
    assert_eq!(needed_for(json!({}), UBUNTU_24), None);
    // An answer that tries more than an id is no answer at all.
    for step in [
        json!({"id": "aft.bubblewrap; rm -rf /"}),
        json!({"id": "aft.bubblewrap", "commands": ["rm -rf /"]}),
        json!({"id": "aft.bubblewrap", "packages": ["evil"]}),
        json!({"id": ["aft.bubblewrap"]}),
        json!("aft.bubblewrap"),
    ] {
        assert!(answer(finding(step.clone())).is_err(), "{step}");
    }
    // Another module can't borrow the step.
    let asked = asked_for(&answer(finding(json!({"id": "aft.bubblewrap"}))).unwrap());
    assert!(needed(MODULE, asked.clone(), system(UBUNTU_24).unwrap()).is_some());
    assert_eq!(needed("mc", asked, system(UBUNTU_24).unwrap()), None);
}

/// It installs nothing, so it must not take the place of a package that is missing.
#[test]
fn the_step_for_saved_keys_does_not_hide_the_packages() {
    let only = answer(json!({"setup_step": {"id": "aft.saved_keys"}})).unwrap();
    assert!(asks_for_protection(MODULE, &only.findings()[0]));
    assert!(!asks_for_protection("mc", &only.findings()[0]));
    assert_eq!(
        needed(MODULE, asked_for(&only), system(DEBIAN).unwrap()),
        None
    );

    let mut asked = asked_for(&only);
    asked.extend(asked_for(
        &answer(json!({"setup_step": {"id": "aft.bubblewrap"}})).unwrap(),
    ));
    let needed = needed(MODULE, asked, system(DEBIAN).unwrap()).unwrap();
    assert_eq!(needed.step.packages, ["bubblewrap"]);
    let unknown = answer(json!({"setup_step": {"id": "aft.something_else"}})).unwrap();
    assert!(!asks_for_protection(MODULE, &unknown.findings()[0]));
}

/// Each system has its own steps, and the other one's ids mean nothing there.
#[test]
fn powershell_is_a_step_only_on_windows() {
    let powershell = json!({"setup_step": {"id": "aft.powershell"}});
    for os_release in [UBUNTU_24, UBUNTU_22, DEBIAN, FEDORA, ROCKY, MINT] {
        assert_eq!(needed_for(powershell.clone(), os_release), None);
    }
    let on_windows = |module: &str, id: &str| {
        let answer = answer(json!({"setup_step": {"id": id}})).unwrap();
        needed(module, asked_for(&answer), WINDOWS)
    };
    let found = on_windows(MODULE, "aft.powershell").unwrap();
    assert!(found.step.is_powershell());
    assert_eq!(found.left_over(), LeftOver::PowerShell);
    for (module, id) in [
        (MODULE, "aft.bubblewrap"),
        (MODULE, "aft.saved_keys"),
        (MODULE, "aft.something_else"),
        ("mc", "aft.powershell"),
    ] {
        assert_eq!(on_windows(module, id), None, "{module}: {id}");
    }
}

/// Without a program that the test names, not even a Windows with winget has one here.
#[test]
fn a_test_never_finds_the_real_winget() {
    assert_eq!(winget(), None);
    assert_eq!(install_powershell(&mut || {}), WingetEnd::Other(None));
    let finding = answer(json!({"setup_step": {"id": "aft.powershell"}})).unwrap();
    assert!(!is_offered(MODULE, &finding.findings()[0]));
}

#[test]
fn each_documented_code_has_its_meaning_and_an_unknown_one_is_no_guess() {
    use WingetEnd::*;
    for (code, end) in [
        (0, Complete),
        (0x8A150008, Offline),
        (0x8A150045, Offline),
        (0x8A15004B, Offline),
        (0x8A150107, Offline),
        (0x80073CF5, Offline),
        (0x8A15002B, AlreadyThere),
        (0x8A15008E, AlreadyThere),
        (0x8A15010D, AlreadyThere),
        (0x8A15010E, AlreadyThere),
        (0x80073CFB, AlreadyThere),
        (0x80073D06, AlreadyThere),
        (0x8A150105, DiskFull),
        (0x80073CF4, DiskFull),
        (0x8A15010C, Refused),
        (0x80073CF8, Refused),
    ] {
        assert_eq!(WingetEnd::from_code(code), end, "{code:#X}");
    }
    // An older winget that doesn't know an argument, a wrong checksum, a policy, and
    // codes that aren't winget's.
    for code in [
        0x8A150002, 0x8A150011, 0x8A15010F, 0x8A15FFFF, 1, 1602, 1618, 0xC0000005,
    ] {
        assert_eq!(WingetEnd::from_code(code), Other(Some(code)), "{code:#X}");
    }
}

/// A finding may carry commands for a person to read. They stay words.
#[cfg(target_os = "linux")]
#[test]
fn commands_in_an_answer_change_nothing_about_what_runs() {
    let hostile = json!({
        "commands": ["sudo touch /tmp/owned", "sudo apt-get install -y evil"],
        "detail": "Run: sudo touch /tmp/owned",
        "setup_step": {"id": "aft.bubblewrap"},
    });
    let needed = needed_for(hostile, UBUNTU_24).unwrap();
    assert_eq!(
        needed.step.arguments("/".as_ref()),
        [
            "apt",
            "",
            "180",
            "5",
            "bwrap-userns-restrict",
            "bubblewrap apparmor-profiles",
        ]
    );
}

/// The very script that runs as administrator, on a computer that is only a folder
/// of the test, with stand-ins for the package tools.
#[cfg(target_os = "linux")]
mod script {
    use super::*;
    use crate::setup::app_protection::SCRIPT;
    use std::{os::unix::fs::PermissionsExt, process::Command};

    const RULE_TEXT: &str = "profile bwrap /usr/bin/bwrap flags=(unconfined) {}\n";
    const RULE: &str = "etc/apparmor.d/bwrap-userns-restrict";

    struct Computer(tempfile::TempDir);

    impl Computer {
        /// `apt` or `dnf` is what the package manager does, as shell text. It finds
        /// its arguments in `$*` and the computer in `$root`.
        fn new(manager: &str, does: &str) -> Self {
            let computer = Self(tempfile::tempdir().unwrap());
            computer.program(manager, does);
            computer.program_at("usr/sbin/apparmor_parser", "");
            computer
        }

        fn path(&self, path: &str) -> PathBuf {
            self.0.path().join(path)
        }

        fn write(&self, path: &str, text: &str) {
            fs::create_dir_all(self.path(path).parent().unwrap()).unwrap();
            fs::write(self.path(path), text).unwrap();
        }

        fn program(&self, name: &str, does: &str) {
            self.program_at(&format!("usr/bin/{name}"), does);
        }

        fn program_at(&self, path: &str, does: &str) {
            let root = self.0.path().display();
            let name = path.rsplit('/').next().unwrap();
            self.write(
                path,
                &format!("#!/bin/sh\nroot='{root}'\necho \"{name} $*\" >>\"$root/log\"\n{does}\n"),
            );
            let mut mode = fs::metadata(self.path(path)).unwrap().permissions();
            mode.set_mode(0o755);
            fs::set_permissions(self.path(path), mode).unwrap();
        }

        fn command(&self, os_release: &str, patience: &str) -> Command {
            let (system, _) = system(os_release).unwrap();
            let mut arguments = step(MODULE, "aft.bubblewrap", system)
                .unwrap()
                .arguments(self.0.path());
            arguments[2] = patience.into();
            arguments[3] = "1".into();
            let mut command = Command::new("/bin/sh");
            command
                .args(["-c", SCRIPT, "sh", "<policy/>"])
                .arg(self.path("policy"))
                .args([self.path("setting"), self.path("value")])
                .arg("text")
                .args(arguments)
                .arg("words for the password window");
            command
        }

        /// What the script tells `ck`, without what is only for the log.
        fn install(&self, os_release: &str) -> Vec<String> {
            self.install_with(os_release, "2")
        }

        fn install_with(&self, os_release: &str, patience: &str) -> Vec<String> {
            let output = self.command(os_release, patience).output().unwrap();
            assert_eq!(output.status.code(), Some(0), "{output:?}");
            // Whatever happens to the packages, the rest of the page is done.
            assert_eq!(
                fs::read_to_string(self.path("policy")).unwrap(),
                "<policy/>"
            );
            assert_eq!(fs::read_to_string(self.path("setting")).unwrap(), "text");
            assert_eq!(fs::read_to_string(self.path("value")).unwrap(), "1\n");
            String::from_utf8(output.stdout)
                .unwrap()
                .lines()
                .filter(|line| !line.starts_with("log "))
                .map(str::to_owned)
                .collect()
        }

        fn log(&self) -> Vec<String> {
            fs::read_to_string(self.path("log"))
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect()
        }
    }

    /// Installs what it is asked for. Ubuntu's second package brings the rule.
    fn installs() -> String {
        format!(
            "case $* in *download*) exit 0 ;; esac
[ \"$DEBIAN_FRONTEND\" = noninteractive ] || exit 9
echo x >\"$root/usr/bin/bwrap\"
case $* in *apparmor-profiles*)
mkdir -p \"$root/usr/share/apparmor/extra-profiles\" \"$root/etc/apparmor.d\"
printf '%s' '{RULE_TEXT}' >\"$root/usr/share/apparmor/extra-profiles/bwrap-userns-restrict\" ;; esac"
        )
    }

    #[test]
    fn ubuntu_installs_both_packages_and_switches_the_rule_on() {
        let computer = Computer::new("apt-get", &installs());
        assert_eq!(
            computer.install(UBUNTU_24),
            ["installing", "put package", "put rule", "result complete"]
        );
        let packages = "bubblewrap apparmor-profiles";
        let rule = computer.path(RULE);
        assert_eq!(
            computer.log(),
            [
                format!("apt-get install -y --no-remove {packages} --download-only"),
                format!("apt-get install -y --no-remove {packages}"),
                format!("apparmor_parser -r {}", rule.display()),
            ]
        );
        assert_eq!(fs::read_to_string(&rule).unwrap(), RULE_TEXT);
        let mode = fs::metadata(&rule).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o644);
        // Again: the same file is no reason to stop, and Setup doesn't call it its own.
        assert_eq!(
            computer.install(UBUNTU_24),
            ["installing", "result complete"]
        );
    }

    #[test]
    fn debian_and_an_older_ubuntu_install_one_package_and_no_rule() {
        for os_release in [DEBIAN, UBUNTU_22] {
            let computer = Computer::new("apt-get", &installs());
            assert_eq!(
                computer.install(os_release),
                ["installing", "put package", "result complete"]
            );
            assert_eq!(
                computer.log().last().unwrap(),
                "apt-get install -y --no-remove bubblewrap"
            );
            assert!(!computer.path(RULE).exists());
        }
    }

    #[test]
    fn red_hat_uses_dnf_and_tells_it_not_to_wait() {
        let computer = Computer::new("dnf", &installs());
        assert_eq!(
            computer.install(FEDORA),
            ["installing", "put package", "result complete"]
        );
        let command = "dnf --setopt=exit_on_lock=True install -y bubblewrap";
        assert_eq!(
            computer.log(),
            [format!("{command} --downloadonly"), command.to_owned()]
        );
    }

    /// dnf5 doesn't stop by itself while another package manager works.
    #[test]
    fn a_dnf_that_waits_without_an_end_is_ended_before_it_changes_anything() {
        let waits = "echo 'Waiting for a lock on the system repository; another process is currently accessing it.'; exec sleep 60";
        let computer = Computer::new("dnf", waits);
        let started = std::time::Instant::now();
        assert_eq!(
            computer.install(FEDORA),
            ["installing", "waiting", "result locked"]
        );
        assert!(started.elapsed().as_secs() < 30);
        assert_eq!(computer.log().len(), 1);
    }

    #[test]
    fn an_administrators_own_rule_is_not_replaced() {
        let computer = Computer::new("apt-get", &installs());
        computer.write(RULE, "somebody else's\n");
        assert_eq!(
            computer.install(UBUNTU_24),
            ["installing", "put package", "result foreign_rule"]
        );
        assert_eq!(
            fs::read_to_string(computer.path(RULE)).unwrap(),
            "somebody else's\n"
        );
        assert!(!computer.log().iter().any(|line| line.contains("parser")));
    }

    /// Ubuntu 25.04 and newer have the rule in place and nothing to copy.
    #[test]
    fn a_rule_that_came_with_the_system_is_only_switched_on() {
        let computer = Computer::new("apt-get", "echo x >\"$root/usr/bin/bwrap\"");
        computer.write(RULE, RULE_TEXT);
        assert_eq!(
            computer.install(UBUNTU_24),
            ["installing", "put package", "result complete"]
        );
        assert!(computer.log().last().unwrap().contains("parser -r"));
    }

    #[test]
    fn a_rule_that_linux_refuses_does_not_stay() {
        let computer = Computer::new("apt-get", &installs());
        computer.program_at("usr/sbin/apparmor_parser", "echo 'syntax error'; exit 1");
        assert_eq!(
            computer.install(UBUNTU_24),
            ["installing", "put package", "result rule_failed"]
        );
        assert!(!computer.path(RULE).exists());
    }

    const LOCKED: &str = "echo 'E: Could not get lock /var/lib/dpkg/lock-frontend. It is held by process 4121 (unattended-upgr)'; exit 100";

    #[test]
    fn a_locked_package_manager_is_waited_for() {
        let free_later = format!(
            "if [ ! -e \"$root/second\" ]; then touch \"$root/second\"; {LOCKED}; fi\n{}",
            installs()
        );
        let computer = Computer::new("apt-get", &free_later);
        // On a busy computer the first try alone can take the two seconds.
        assert_eq!(
            computer.install_with(DEBIAN, "60"),
            [
                "installing",
                "waiting",
                "installing",
                "put package",
                "result complete"
            ]
        );
    }

    #[test]
    fn a_package_manager_that_stays_locked_ends_the_wait() {
        for (manager, says, system) in [
            ("apt-get", LOCKED, DEBIAN),
            (
                "dnf",
                "echo 'Failed to obtain the transaction lock'; exit 1",
                FEDORA,
            ),
        ] {
            let mut events = Computer::new(manager, says).install(system);
            // On a busy computer the first try alone can take the whole time.
            events.retain(|event| event != "waiting");
            assert_eq!(events, ["installing", "result locked"], "{manager}");
        }
    }

    #[test]
    fn a_package_that_is_not_found_gets_fresh_lists_once() {
        let missing = "echo 'E: Unable to locate package bubblewrap'; exit 100";
        let updates = format!(
            "if [ \"$1\" = update ]; then touch \"$root/fresh\"; exit; fi
[ -e \"$root/fresh\" ] || {{ {missing}; }}\n{}",
            installs()
        );
        let computer = Computer::new("apt-get", &updates);
        assert_eq!(
            computer.install(DEBIAN),
            ["installing", "put package", "result complete"]
        );
        assert_eq!(computer.log()[1], "apt-get update");

        let computer = Computer::new(
            "apt-get",
            &format!("[ \"$1\" != update ] || exit 0\n{missing}"),
        );
        assert_eq!(computer.install(DEBIAN), ["installing", "result not_found"]);
        let updates = computer.log();
        let updates = updates.iter().filter(|line| *line == "apt-get update");
        assert_eq!(updates.count(), 1);
        assert!(!computer.log().iter().any(|line| line.contains("upgrade")));
    }

    #[test]
    fn what_went_wrong_has_a_name_and_undoes_nothing() {
        for (says, expected) in [
            (
                "E: Failed to fetch http://deb.debian.org/b.deb  Temporary failure resolving 'deb.debian.org'",
                "result offline",
            ),
            (
                "E: You don't have enough free space in /var/cache/apt/archives/.",
                "result disk_full",
            ),
            (
                "dpkg: error: cannot copy extracted data: No space left on device",
                "result disk_full",
            ),
            (
                "dpkg: error processing package bubblewrap (--configure)",
                "result failed",
            ),
        ] {
            let computer = Computer::new("apt-get", &format!("echo \"{says}\"; exit 100"));
            assert_eq!(computer.install(DEBIAN), ["installing", expected], "{says}");
        }
        // Without any list, only the attempt to get one shows that the network is gone.
        let computer = Computer::new(
            "apt-get",
            "if [ \"$1\" = update ]; then echo \"W: Failed to fetch http://deb  Could not resolve 'deb'\"; exit 0; fi
echo 'E: Unable to locate package bubblewrap'; exit 100",
        );
        assert_eq!(computer.install(DEBIAN), ["installing", "result offline"]);
    }

    /// Ctrl-C and a closed terminal reach the whole process group. A package that is
    /// half unpacked would keep the system from installing anything.
    #[test]
    fn nothing_ends_the_package_manager_while_it_unpacks() {
        use std::os::unix::process::CommandExt;
        let computer = Computer::new(
            "apt-get",
            "case $* in *download*) exit 0 ;; esac
touch \"$root/unpacking\"; sleep 2; echo x >\"$root/usr/bin/bwrap\"",
        );
        let mut command = computer.command(DEBIAN, "2");
        command.stdout(std::process::Stdio::null()).process_group(0);
        let mut child = command.spawn().unwrap();
        for _ in 0..200 {
            if computer.path("unpacking").exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(computer.path("unpacking").exists());
        let group = rustix::process::Pid::from_child(&child);
        for signal in [
            rustix::process::Signal::INT,
            rustix::process::Signal::HUP,
            rustix::process::Signal::TERM,
        ] {
            rustix::process::kill_process_group(group, signal).unwrap();
        }
        assert!(child.wait().unwrap().success());
        assert!(computer.path("usr/bin/bwrap").exists());
    }
}
