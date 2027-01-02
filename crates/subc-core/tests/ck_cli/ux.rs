#[path = "../../src/bin/ck_help/schema.rs"]
mod schema;

use super::{assert_exit, ck_command, text, TempDir};

fn paths() -> impl Iterator<Item = &'static schema::CommandSpec> {
    std::iter::once(&schema::ROOT).chain(schema::COMMANDS.iter().flat_map(|group| *group))
}

#[test]
fn ck_ux_restore_help_matches_its_pin() {
    let output = ck_command().args(["restore", "--help"]).output().unwrap();
    assert_exit(&output, 0);
    assert!(output.stderr.is_empty());
    assert_eq!(
        text(&output.stdout),
        include_str!("../golden/ck-restore-help.txt")
    );
}

#[test]
fn ck_ux_every_path_has_its_own_offline_help() {
    let path = TempDir::new("ck-ux-empty-path");
    for spec in paths() {
        let name = if spec.path.is_empty() {
            "ck".to_owned()
        } else {
            format!("ck {}", spec.path)
        };
        let words = spec.path.split_whitespace().collect::<Vec<_>>();
        let mut invocations = vec![
            [words.as_slice(), &["--help"]].concat(),
            [words.as_slice(), &["-h"]].concat(),
            [&["help"][..], &words].concat(),
        ];
        if spec.path == "help" {
            invocations[2] = vec!["help", "help"];
        }
        for args in invocations {
            let output = ck_command()
                .args(&args)
                .env("PATH", path.path())
                .output()
                .unwrap();
            assert_exit(&output, 0);
            assert!(
                output.stderr.is_empty(),
                "{args:?}: {}",
                text(&output.stderr)
            );
            let help = text(&output.stdout);
            assert!(
                help.starts_with(&format!("{name} — {}", spec.summary)),
                "{args:?}: {help}"
            );
            assert!(
                help.contains(&format!("usage:\n  {name}")),
                "{args:?}: {help}"
            );
            assert!(
                spec.arguments.is_empty() || help.contains(spec.arguments),
                "{args:?}: {help}"
            );
            assert!(
                spec.detail.is_empty() || help.contains(spec.detail.trim_end()),
                "{args:?}: {help}"
            );
            for option in spec.options.iter().filter(|option| option.hidden) {
                assert!(!help.contains(option.names), "{args:?}: {help}");
            }
            for option in spec.options.iter().filter(|option| !option.hidden) {
                for alias in option.names.split('|') {
                    assert!(option.matches(alias));
                    assert!(
                        help.contains(alias),
                        "{args:?}: {alias} missing from {help}"
                    );
                }
                assert!(help.contains(option.summary), "{args:?}: {help}");
                if let Some(value) = option.value {
                    assert!(help.contains(&format!("<{value}>")), "{args:?}: {help}");
                }
            }
            if spec.json {
                assert!(help.contains("--json"), "{args:?}: {help}");
            }
            for child in paths() {
                let direct = if spec.path.is_empty() {
                    Some(child.path)
                } else {
                    child
                        .path
                        .strip_prefix(spec.path)
                        .and_then(|path| path.strip_prefix(' '))
                };
                if let Some(name) = direct.filter(|name| !name.is_empty() && !name.contains(' ')) {
                    let line = format!("  {name:<16} {}", child.summary);
                    assert_eq!(
                        help.lines().any(|row| row == line),
                        !child.hidden,
                        "{args:?}: {help}"
                    );
                }
            }
        }
    }
}

/// A key file is a key in plain text on the disk. It keeps working for those who have
/// one, and nobody is led to make another.
#[test]
fn ck_ux_setup_takes_a_key_file_and_no_help_speaks_of_it() {
    let run = |args: &[&str]| {
        let output = ck_command().args(args).output().unwrap();
        format!("{}{}", text(&output.stderr), text(&output.stdout))
    };
    assert!(!run(&["setup", "--help"]).contains("--key-path"));
    let taken = run(&["setup", "--key-path"]);
    assert!(taken.contains("--key-path requires a value"), "{taken}");
}

#[test]
fn ck_ux_malformed_options_point_to_the_selected_help() {
    for spec in paths() {
        let command = spec.path.split_whitespace().collect::<Vec<_>>();
        let path = if spec.path.is_empty() {
            "ck".to_string()
        } else {
            format!("ck {}", spec.path)
        };
        for flag in std::iter::once("--ck-test-unknown").chain(
            spec.options
                .iter()
                .filter(|option| option.value.is_some() && !option.value_optional)
                .map(|option| option.names.split('|').next().unwrap()),
        ) {
            let output = ck_command().args(&command).arg(flag).output().unwrap();
            assert_exit(&output, 2);
            let message = format!("{}{}", text(&output.stderr), text(&output.stdout));
            assert!(message.contains(flag), "{path}: {message}");
            assert!(
                message.contains(&format!("{path} --help")),
                "{path}: {message}"
            );
        }
    }
}

#[test]
fn ck_ux_refuses_unsupported_json_in_both_positions() {
    for (command, extra) in [
        (&["setup"][..], &["--dry-run"][..]),
        (&["setup", "operator-prompt"][..], &[][..]),
        (&["daemon", "lint"][..], &[][..]),
        (&["module", "check-script"][..], &["fixture.py"][..]),
        (&["upgrade", "--record-current"][..], &[][..]),
        (&["doctor", "--agent", "--stream"][..], &[][..]),
    ] {
        for args in [
            [&["--json"][..], command, extra].concat(),
            [command, extra, &["--json"][..]].concat(),
        ] {
            let output = ck_command().args(&args).output().unwrap();
            assert_exit(&output, 2);
            let message = format!("{}{}", text(&output.stderr), text(&output.stdout));
            assert!(
                message.contains(&format!(
                    "--json is not supported for ck {}",
                    command.join(" ")
                )),
                "{args:?}: {message}"
            );
        }
    }
}

#[test]
fn ck_ux_bare_json_refuses_without_running_the_dashboard() {
    let output = ck_command().arg("--json").output().unwrap();
    assert_exit(&output, 2);
    assert!(output.stdout.is_empty());
    assert!(text(&output.stderr).contains("--json needs a command"));
}

/// Programs that `ck` can ask, and a record of how often it started them.
#[cfg(unix)]
struct Programs(TempDir);

#[cfg(unix)]
impl Programs {
    fn add(&self, name: &str, body: &str) {
        super::write_domain_program(&self.0.join("bin"), name, body);
    }

    /// Runs `ck` and returns what it printed and which programs it asked.
    fn ck(&self, arg: &str, limit_ms: &str) -> (String, Vec<String>) {
        let log = self.0.join("asked");
        let _ = std::fs::remove_file(&log);
        let system = super::system_path_only();
        let folders = std::iter::once(self.0.join("bin")).chain(std::env::split_paths(&system));
        let path = std::env::join_paths(folders).unwrap();
        let output = ck_command()
            .arg(arg)
            .env("PATH", path)
            .env("CK_UPDATE_CACHE_PATH", self.0.join("update-metadata.json"))
            .env("CK_TEST_INVOCATION_LOG", &log)
            .env("CK_TEST_DOMAIN_PROBE_TIMEOUT_MS", limit_ms)
            .output()
            .unwrap();
        let mut asked: Vec<_> = std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .map(|line| line.rsplit('/').next().unwrap().to_owned())
            .collect();
        asked.sort();
        (text(&output.stdout).to_owned(), asked)
    }
}

#[cfg(unix)]
#[test]
fn a_program_that_did_not_answer_is_asked_again() {
    let programs = Programs(TempDir::new("ck-ux-slow-program"));
    let warm = programs.0.join("warm");
    let cold_starts = [("slow", "exec sleep 30"), ("killed", "kill -9 $$")];
    for (name, cold) in cold_starts {
        programs.add(
            &format!("ck-{name}"),
            &format!(
                "[ \"$1\" = --ck-domain ] || {{ echo ran; exit; }}\n[ -e '{}' ] || {cold}\necho headline",
                warm.display()
            ),
        );
        assert_eq!(programs.ck(name, "300").0, "");
    }
    std::fs::write(&warm, "").unwrap();
    for (name, _) in cold_starts {
        let asked = vec![format!("ck-{name}")];
        assert_eq!(programs.ck(name, "8000"), ("ran\n".into(), asked));
        assert_eq!(programs.ck(name, "8000"), ("ran\n".into(), vec![]));
    }
}

#[cfg(unix)]
#[test]
fn a_stored_no_from_an_older_ck_does_not_count() {
    let programs = Programs(TempDir::new("ck-ux-older-answers"));
    for name in ["refused", "known"] {
        programs.add(&format!("ck-{name}"), "echo ran");
        programs.ck(name, "8000");
    }
    let path = programs.0.join("domain-probes.json");
    let mut stored: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    for (program, entry) in stored["entries"].as_object_mut().unwrap() {
        entry.as_object_mut().unwrap().remove("ended").unwrap();
        if program.ends_with("ck-refused") {
            entry["headline"] = serde_json::Value::Null;
        }
    }
    std::fs::write(&path, stored.to_string()).unwrap();
    let asked = vec!["ck-refused".to_owned()];
    assert_eq!(programs.ck("refused", "8000"), ("ran\n".into(), asked));
    assert_eq!(programs.ck("known", "8000"), ("ran\n".into(), vec![]));
}

#[cfg(unix)]
#[test]
fn help_starts_only_programs_without_a_stored_answer() {
    let programs = Programs(TempDir::new("ck-ux-help-programs"));
    programs.add("ck-first", "echo 'first headline'");
    programs.add("ck-part", "exit 2");
    let (first, asked) = programs.ck("--help", "8000");
    assert_eq!(asked, ["ck-first", "ck-part"]);
    assert!(first.contains("first headline"), "{first}");
    assert_eq!(programs.ck("--help", "8000"), (first.clone(), vec![]));

    // A program that is too slow is missing from this page only.
    let warm = programs.0.join("warm");
    programs.add(
        "ck-late",
        &format!(
            "[ -e '{}' ] || exec sleep 30\necho 'late headline'",
            warm.display()
        ),
    );
    let asked = vec!["ck-late".to_owned()];
    assert_eq!(programs.ck("--help", "300"), (first, asked.clone()));
    std::fs::write(&warm, "").unwrap();
    let (page, again) = programs.ck("--help", "8000");
    assert_eq!(again, asked);
    assert!(page.contains("late headline"), "{page}");
}

#[cfg(unix)]
#[test]
fn ck_ux_external_forwarding_keeps_the_tail_and_refuses_leading_options() {
    let temp = TempDir::new("ck-ux-models");
    let fixture = r#"if [ "$1" = --ck-domain ]; then echo 'fixture model commands'; exit 0; fi
printf '<%s>\n' "$@""#;
    let bin = temp.join("bin");
    super::write_domain_program(&bin, "ck-models", fixture);
    let run = |args: &[&str]| {
        ck_command()
            .args(args)
            .env("PATH", &bin)
            .env("CK_UPDATE_CACHE_PATH", temp.join("update-metadata.json"))
            .env("CK_TEST_DOMAIN_PROBE_TIMEOUT_MS", "8000")
            .output()
            .unwrap()
    };
    for (args, expected) in [
        (&["models", "--help"][..], "<--help>\n"),
        (&["models", "get", "-h"][..], "<get>\n<-h>\n"),
        (&["models", "get", "--help"][..], "<get>\n<--help>\n"),
        (&["help", "models", "get"][..], "<get>\n<--help>\n"),
    ] {
        let output = run(args);
        assert_exit(&output, 0);
        assert_eq!(text(&output.stdout), expected);
    }
    assert!(!temp.join("domain-probes.json").exists());
    for (args, hint) in [
        (&["--json", "models", "get"][..], "ck models get --json"),
        (
            &["--subc", "fixture", "models"][..],
            "ck models --subc fixture",
        ),
    ] {
        let output = run(args);
        assert_exit(&output, 2);
        assert!(output.stdout.is_empty());
        assert!(text(&output.stderr).contains(hint));
    }
    let output = run(&["models", "get", "--json", "two words"]);
    assert_exit(&output, 0);
    assert_eq!(text(&output.stdout), "<get>\n<--json>\n<two words>\n");
    assert!(temp.join("domain-probes.json").exists());
}
