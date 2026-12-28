#![forbid(unsafe_code)]

use std::{
    env, fs,
    io::{self, BufRead as _, Write as _},
    path::PathBuf,
    process,
};

use serde_json::{json, Value};

const START: &str = "{\"schema\":\"ck.setup.event/v1\",\"seq\":1,\"type\":\"start\"}\n";

fn main() {
    let exe = env::current_exe().unwrap();
    let install = exe.parent().unwrap().parent().unwrap();
    let fixture = PathBuf::from(env::var_os("CK_HANDOFF_PROBE_DIR").unwrap());
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(install.join("installer.lock"))
        .unwrap();
    lock.try_lock().expect("bootstrap must release its lock");
    // A continued setup leaves an unfinished journal to the installed `ck`.
    if env::var_os("CK_HANDOFF_PROBE_JOURNAL").is_none() {
        assert!(!install.join("installer.journal").exists());
    }
    let inventory: Value =
        serde_json::from_slice(&fs::read(install.join("installer-manifest.json")).unwrap())
            .unwrap();
    drop(lock);
    assert!(fs::read_dir(env::temp_dir()).unwrap().all(|entry| !entry
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with("ck-bootstrap-")));

    let vars: serde_json::Map<String, Value> = [
        "CK_RELEASE_INDEX_URL",
        "CK_TEST_RELEASE_INDEX_PUBKEY",
        "CK_BOOTSTRAP_PROFILE",
        "CK_BOOTSTRAP_PROFILE_KIND",
        "CK_BOOTSTRAP_WINDOWS_PATH",
    ]
    .into_iter()
    .filter_map(|name| env::var(name).ok().map(|value| (name.into(), json!(value))))
    .collect();
    let observation = json!({
        "pid": process::id(), "exe": exe, "inventory": inventory,
        "args": env::args().skip(1).collect::<Vec<_>>(), "vars": vars,
    });
    let mut stdout = io::stdout().lock();
    // A broken reader is not a cancellation signal.
    let _ = stdout.write_all(START.as_bytes());
    let _ = stdout.flush();
    fs::write(fixture.join("started.json"), observation.to_string()).unwrap();
    let mut input = String::new();
    io::stdin().lock().read_line(&mut input).unwrap();
    let (tail, code) = match input.as_str() {
        "{\"type\":\"answer\",\"id\":1,\"choice\":0}\n" => (end(17), 17),
        "{\"type\":\"stop\"}\n" => (
            format!(
                "{{\"schema\":\"ck.setup.event/v1\",\"seq\":2,\"type\":\"stopping\"}}\n{}",
                end_at(3, 130)
            ),
            130,
        ),
        "" => (end(0), 0),
        "missing end\n" => (String::new(), 0),
        "truncated\n" => ("{\"schema\":\"ck.setup.event/v1\"".into(), 5),
        "contradictory status\n" => (end(0), 7),
        // Make stdout closure observable without coupling it to the exit status.
        "stdout closed\n" => {
            assert!(stdout
                .write_all(b"reader closed\n")
                .and_then(|()| stdout.flush())
                .is_err());
            (String::new(), 11)
        }
        _ => panic!("the handoff did not preserve the probe's input"),
    };
    let _ = stdout.write_all(tail.as_bytes());
    let _ = stdout.flush();
    fs::write(fixture.join("finished"), code.to_string()).unwrap();
    process::exit(code);
}

fn end(code: i32) -> String {
    end_at(2, code)
}

fn end_at(seq: i32, code: i32) -> String {
    format!("{{\"schema\":\"ck.setup.event/v1\",\"seq\":{seq},\"type\":\"end\",\"exit_code\":{code}}}\n")
}
