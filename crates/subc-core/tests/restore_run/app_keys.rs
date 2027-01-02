use super::{fs, Command, Output, Rig, Stdio};
use serde_json::Value;
use std::{io::ErrorKind, time::Duration};
use tokio::io::AsyncWriteExt as _;

#[cfg(unix)]
use super::recovery_terminal as terminal;
#[cfg(windows)]
#[path = "../common/redirected_terminal.rs"]
#[allow(dead_code)]
mod terminal;

fn command(rig: &Rig, args: &[&str]) -> Command {
    let mut command = Command::new(rig.program("ck"));
    rig.isolate(&mut command);
    command.current_dir(&rig.root).arg("restore").args(args);
    command
}

pub(super) async fn pipe(rig: &Rig, args: &[&str], input: &[u8]) -> Output {
    let mut child = tokio::process::Command::from(command(rig, args));
    let mut child = child
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(90), async {
        let mut stdin = child.stdin.take().unwrap();
        if let Err(error) = stdin.write_all(input).await {
            // Usage errors and --without-key do not read stdin.
            assert_eq!(error.kind(), ErrorKind::BrokenPipe);
        }
        drop(stdin);
        child.wait_with_output().await.unwrap()
    })
    .await
    .expect("ck restore did not answer")
}

#[tokio::test]
async fn restore_key_cli_matches_the_app_vectors() {
    let vectors: Value = serde_json::from_str(include_str!(
        "../../../../vectors/ck-restore-key-v1/answers.json"
    ))
    .unwrap();
    let words = vectors["words"].as_str().unwrap();
    let mut rig = Rig::install();
    rig.install_recovery_vault();
    rig.start_service().await;
    let calls = rig.root.join("fixture/app-key-calls");
    for case in vectors["cases"].as_array().unwrap() {
        let name = case["case"].as_str().unwrap();
        rig.case = name.into();
        rig.flag("app-key-case", name);
        let args: Vec<_> = case["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|arg| arg.as_str().unwrap())
            .collect();
        let exit = case["exit"].as_i64().unwrap() as i32;
        let stdout = case["stdout"].as_str().unwrap();
        let stderr = case["stderr"].as_str().unwrap_or_default();
        let stdin = &case["stdin"];
        if stdin["terminal"].as_bool() == Some(true) {
            let (out, terminal) = terminal::Tty::start(&command(&rig, &args)).finish(exit as u32);
            assert_eq!(out, stdout, "{name}");
            // A Windows console gives the screen contents, not the raw line ending.
            assert_eq!(terminal.trim_end(), stderr.trim_end(), "{name}");
        } else {
            let input = match stdin.as_str() {
                Some(text) => text.as_bytes().to_vec(),
                None => {
                    let mut input = words.as_bytes().to_vec();
                    if let Some(size) = stdin["pad_words_to_bytes"].as_u64() {
                        input.resize(size as usize, b' ');
                    } else {
                        input.push(stdin["append_byte"].as_u64().unwrap() as u8);
                    }
                    input
                }
            };
            let out = pipe(&rig, &args, &input).await;
            assert_eq!(out.status.code(), Some(exit), "{name}: {out:?}");
            assert_eq!(String::from_utf8_lossy(&out.stdout), stdout, "{name}");
            assert_eq!(String::from_utf8_lossy(&out.stderr), stderr, "{name}");
        }
        if case["helper"].is_null() {
            assert!(!calls.exists(), "{name} reached the vault");
        } else {
            assert_eq!(fs::read_to_string(&calls).unwrap(), format!("{name}\n"));
            fs::remove_file(&calls).unwrap();
        }
    }
    let status = rig.try_status().await.unwrap();
    assert!(status.run.is_none() && status.recent.is_empty());
    assert!(fs::read_to_string(rig.root.join("questions"))
        .unwrap_or_default()
        .is_empty());
}
