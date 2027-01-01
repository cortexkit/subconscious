//! `ck setup operator-prompt --stream` on a real Windows, with stand-ins for winget and
//! for the module that asks for PowerShell 7. The tests on Linux cover the rest of the
//! page. Only here a program can end with winget's own exit codes.

use super::*;
use std::{
    io::{BufRead, BufReader, Write},
    process::Stdio,
};

struct Windows {
    fixture: SetupFixture,
    index: SignedIndex,
}

impl Windows {
    /// The stand-in for winget notes its arguments and then does `winget`. After it has
    /// copied `works` to `%answer%`, the module misses nothing any more.
    fn new(name: &str, winget: &str) -> Self {
        let computer = Self {
            fixture: SetupFixture::installed(name),
            index: serve_signed_index(|base| setup_index(base, None)),
        };
        let folder = computer.folder();
        // A batch file can't stand in for the module: its doctor's arguments come in
        // quotes, and cmd.exe takes the outer ones away.
        common::copy_executable(
            Path::new(env!("CARGO_BIN_EXE_doctor-module-fixture")),
            &folder.join("aft.exe"),
        );
        let answers = computer.fixture.data_home.join("doctor-fixture");
        fs::create_dir_all(&answers).unwrap();
        let answer = |findings: Value| {
            json!({"schema": "ck.doctor-check/v1", "findings": findings}).to_string()
        };
        let finding = json!({
            "id": "sandbox.no_shell", "severity": "error", "summary": "No shell",
            "evidence": [], "fix": {"class": "none", "needs_stop": false},
            "setup_step": {"id": "aft.powershell"},
        });
        fs::write(answers.join("aft.answer"), answer(json!([finding]))).unwrap();
        fs::write(folder.join("works"), answer(json!([]))).unwrap();
        let script = format!(
            "@echo off\necho %*>>\"%~dp0arguments\"\nset answer={}\n{winget}\n",
            answers.join("aft.answer").display()
        );
        fs::write(folder.join("winget.cmd"), script.replace('\n', "\r\n")).unwrap();
        let config = computer.fixture.config_home.join("cortexkit/subc.jsonc");
        let mut settings: Value =
            serde_json::from_str(&fs::read_to_string(&config).unwrap()).unwrap();
        settings["modules"]["aft"]["program"] = json!(folder.join("aft.exe"));
        fs::write(&config, settings.to_string()).unwrap();
        computer
    }

    fn folder(&self) -> &Path {
        &self.fixture.tools
    }

    /// The states of the part and their texts, after "Do it now".
    fn stream(&self, patience: &str) -> Vec<(String, String)> {
        let mut child = self
            .fixture
            .command(&self.index, &["setup", "operator-prompt", "--stream"])
            .env("CK_TEST_WINGET", self.folder().join("winget.cmd"))
            .env("CK_TEST_PACKAGE_PATIENCE", patience)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        let mut parts = Vec::new();
        let mut log = PathBuf::new();
        for line in BufReader::new(child.stdout.take().unwrap()).lines() {
            let line = line.unwrap();
            let event: Value = serde_json::from_str(&line).unwrap();
            match event["type"].as_str().unwrap() {
                "question" => {
                    assert_eq!(event["title"], "One thing that Fonsos need on Windows");
                    let answer = json!({"type": "answer", "id": event["id"], "choice": 0});
                    writeln!(input, "{answer}").unwrap();
                }
                "part" => {
                    let member = |name: &str| event[name].as_str().unwrap().to_owned();
                    parts.push((member("state"), member("text")));
                }
                "start" => log = event["log_path"].as_str().unwrap().into(),
                "plan" => assert_eq!(event["parts"][0]["name"], "PowerShell 7"),
                "prompt" | "prompt_end" | "error" => panic!("{line}"),
                _ => {}
            }
        }
        // Shown only when the test fails.
        println!("{}", fs::read_to_string(&log).unwrap());
        assert_eq!(child.wait().unwrap().code(), Some(0));
        parts
    }
}

#[test]
fn winget_gets_exactly_these_arguments() {
    let computer = Windows::new(
        "powershell-done",
        "copy /y \"%~dp0works\" \"%answer%\" >nul\nexit /b 0",
    );
    let parts = computer.stream("60");
    assert_eq!(parts[0].0, "working");
    assert_eq!(
        parts[1],
        (
            "done".into(),
            "CortexKit can keep your Fonsos' commands within their limits on this computer.".into()
        )
    );
    let arguments = fs::read_to_string(computer.folder().join("arguments")).unwrap();
    assert_eq!(
        arguments.trim_end(),
        "install --id Microsoft.PowerShell --exact --source winget --accept-source-agreements --accept-package-agreements --disable-interactivity"
    );
}

#[test]
fn wingets_exit_codes_reach_the_page() {
    for (name, code, state, text) in [
        ("refused", 0x8A15_010C_u32, "not_now", "Not set up yet."),
        ("offline", 0x8A15_0008, "limited", "Setup couldn't download"),
        ("full", 0x8007_3CF4, "limited", "The disk is full"),
        ("unknown", 0x8A15_0011, "limited", "Setup's log says why"),
    ] {
        let winget = format!("exit /b {}", code.cast_signed());
        let computer = Windows::new(&format!("powershell-{name}"), &winget);
        let parts = computer.stream("60");
        assert_eq!(parts[1].0, state, "{name}: {parts:?}");
        assert!(parts[1].1.contains(text), "{name}: {parts:?}");
    }
}

/// Also what winget started is ended. If it went on, it would hold the output open or
/// write its file.
#[test]
fn a_winget_that_never_ends_is_ended_with_everything_it_started() {
    let computer = Windows::new(
        "powershell-hangs",
        "ping -n 12 127.0.0.1 >nul\necho.>\"%~dp0went-on\"",
    );
    let started = Instant::now();
    let parts = computer.stream("2");
    assert_eq!(parts[1].0, "limited", "{parts:?}");
    assert!(parts[1].1.contains("after 15 minutes"), "{parts:?}");
    std::thread::sleep(Duration::from_secs(15).saturating_sub(started.elapsed()));
    assert!(!computer.folder().join("went-on").exists());
}
