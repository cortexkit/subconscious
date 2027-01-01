use super::*;
use std::{
    process::Command,
    time::{Duration, Instant},
};

const SYSTEMCTL: &str = "/usr/bin/systemctl";

struct StopUnit(String);
impl Drop for StopUnit {
    fn drop(&mut self) {
        let _ = Command::new(SYSTEMCTL)
            .args(["--user", "stop", &self.0])
            .output();
    }
}

#[test]
fn update_consent_worker_survives_its_systemd_service() {
    const MARKER: &str = "SUBC_TEST_UPDATE_SCOPE_INFO";
    let systemctl = || {
        let mut command = Command::new(SYSTEMCTL);
        command.arg("--user");
        command
    };
    if let Some(marker) = std::env::var_os(MARKER) {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                assert!(in_service_unit().unwrap());
                // `detached` takes no link, and newer systems have one at /bin/sleep.
                let shell = Path::new("/bin/sh").canonicalize().unwrap();
                let pid = detached(shell, vec!["-c".into(), "exec sleep 600".into()])
                    .await
                    .unwrap();
                assert!(subc_os::user_scope::is_in_scope(
                    pid,
                    &format!("cortexkit-update-{pid}.scope")
                )
                .unwrap());
                std::fs::write(marker, pid.to_string()).unwrap();
                std::future::pending::<()>().await;
            });
        return;
    }
    if !Path::new("/usr/bin/systemd-run").is_file()
        || !systemctl()
            .arg("show-environment")
            .output()
            .is_ok_and(|output| output.status.success())
    {
        eprintln!("skipping scope case: systemd user manager is not reachable");
        return;
    }
    let scratch = cortexkit_test_support::ScratchDir::new("update-worker-scope");
    let marker = scratch.join("pid");
    let said = scratch.join("service.log");
    let parent = StopUnit(format!(
        "cortexkit-update-test-{}.service",
        std::process::id()
    ));
    let test = concat!(
        module_path!(),
        "::update_consent_worker_survives_its_systemd_service"
    );
    let test = test.split_once("::").unwrap().1;
    let result = Command::new("/usr/bin/systemd-run")
        .args([
            "--user",
            "--unit",
            &parent.0,
            "--property=Type=exec",
            "--property=KillMode=control-group",
        ])
        .arg(format!("--setenv={MARKER}={}", marker.display()))
        .arg(format!("--property=StandardOutput=file:{}", said.display()))
        .arg("--property=StandardError=inherit")
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let until = Instant::now() + Duration::from_secs(8);
    let pid = loop {
        if let Some(pid) = std::fs::read_to_string(&marker)
            .ok()
            .and_then(|text| text.parse::<u32>().ok())
        {
            break pid;
        }
        assert!(
            Instant::now() < until,
            "the service did not start an update worker: {}",
            std::fs::read_to_string(&said).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    let scope = StopUnit(format!("cortexkit-update-{pid}.scope"));
    assert!(systemctl()
        .args(["stop", &parent.0])
        .status()
        .unwrap()
        .success());
    assert!(subc_os::user_scope::is_in_scope(pid, &scope.0).unwrap());
    assert_eq!(
        subc_os::process_identity::liveness(pid, None),
        subc_os::process_identity::Liveness::Alive
    );
}
