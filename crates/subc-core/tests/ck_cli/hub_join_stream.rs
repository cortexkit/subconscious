//! What `ck hub join --stream` answers before it reaches a service. The join
//! itself is tested against scripted replies beside its code.

use super::*;

fn lines(command: &mut Command, code: i32) -> Vec<Value> {
    let output = command.stdin(std::process::Stdio::null()).output().unwrap();
    assert_exit(&output, code);
    let lines: Vec<Value> = text(&output.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    for (index, line) in lines.iter().enumerate() {
        assert_eq!(line["schema"], "ck.hub.join.event/v1");
        assert_eq!(line["seq"], index + 1);
    }
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert_eq!(lines[0]["type"], "start");
    assert_eq!(lines[1]["type"], "failed");
    assert_eq!(lines[1]["changed"], false);
    assert_eq!(lines[2]["type"], "end");
    assert_eq!(lines[2]["exit_code"], code);
    lines
}

#[test]
fn hub_join_stream_answers_wrong_arguments_in_json_lines() {
    for args in [
        &["hub", "join", "--stream"][..],
        &["hub", "join", "Studio", "--stream", "--json"],
        &["--json", "hub", "join", "Studio", "--stream"],
        &["hub", "join", "--cancel", "--stream"],
        &["hub", "join", "Studio", "--stream", "--resume"],
        &["hub", "join", "Studio", "--stream", "--wait"],
    ] {
        let lines = lines(ck_command().args(args), 2);
        assert_eq!(lines[1]["code"], "bad_args", "{args:?}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let mut ckni = ck_command();
        ckni.arg0("ckni")
            .args(["hub", "join", "Studio", "--stream"]);
        assert_eq!(lines(&mut ckni, 2)[1]["code"], "ckni");
    }
}

#[test]
fn hub_join_stream_says_when_the_service_is_not_running() {
    let home = TempDir::new("ck-hub-join-stream");
    let mut command = ck_command();
    command
        .arg("--subc")
        .arg(home.join("no-daemon.json"))
        .args(["hub", "join", "Studio", "--stream", "--yes-if-empty"]);
    let lines = lines(&mut command, 1);
    assert_eq!(lines[0]["computer"], "Studio");
    assert_eq!(lines[0]["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(lines[1]["code"], "service_not_running");
}

#[test]
fn hub_join_options_for_programs_need_the_stream() {
    for flag in ["--resume", "--yes-if-empty"] {
        let output = ck_command()
            .args(["hub", "join", "Studio", flag])
            .output()
            .unwrap();
        assert_exit(&output, 2);
        assert!(output.stdout.is_empty());
    }
}
