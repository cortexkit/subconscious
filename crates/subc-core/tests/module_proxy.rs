#![forbid(unsafe_code)]
#![cfg(unix)]

//! Modules get the proxy from the service's settings in their environment, at each
//! start, whatever the service itself inherited.

use std::{
    collections::BTreeMap,
    fs,
    os::unix::process::CommandExt,
    path::PathBuf,
    process::{Child, Stdio},
    thread,
    time::{Duration, Instant},
};

use cortexkit_test_support::{ckdev_binary, dev_command, ScratchDir};
use serde_json::json;

struct Service {
    root: ScratchDir,
    child: Child,
}

impl Drop for Service {
    fn drop(&mut self) {
        for module in ["plain", "own"] {
            if let Some((pid, _)) = self.started(module) {
                let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Service {
    /// The service inherits a proxy for everything, as from a shell.
    fn start() -> Self {
        let root = ScratchDir::new("module-proxy");
        for folder in ["config/cortexkit", "data", "home", "runtime"] {
            fs::create_dir_all(root.join(folder)).unwrap();
        }
        let module = |name: &str, own: serde_json::Value| {
            let file = root.join(name);
            let file = file.display();
            // Complete at once, so that a reader never sees half of it.
            let script = format!(
                "(echo PID=$$; env) > '{file}.new'; mv '{file}.new' '{file}'; exec sleep 600"
            );
            json!({
                "program":"/bin/sh", "args":["-c", script], "protocol":"none", "env":own,
                "restart":{"max_restarts":20, "backoff_ms":50, "max_backoff_ms":50},
            })
        };
        let document = json!({"version":1, "modules":{
            "plain":module("plain", json!({})),
            "own":module("own", json!({"HTTPS_PROXY":"http://own.example:1"})),
        }});
        fs::write(
            root.join("config/cortexkit/subc.jsonc"),
            document.to_string(),
        )
        .unwrap();
        let child = dev_command(ckdev_binary(env!("CARGO_BIN_EXE_ck-subc")))
            // Without it, the service reads none of its own settings. The definitions
            // that Setup writes for the service always have it.
            .arg("--config-store-root")
            .arg(root.join("config-store"))
            .process_group(0)
            .env("HOME", root.join("home"))
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_RUNTIME_DIR", root.join("runtime"))
            .env("SUBC_PORT", "0")
            .env("SUBC_CGROUP_PLACEMENT", "disabled")
            .env_remove("CK_LOG")
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .env("HTTPS_PROXY", "http://shell.example:1")
            .env("ALL_PROXY", "http://shell.example:1")
            .env("all_proxy", "http://shell.example:1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Self { root, child }
    }

    fn settings(&self) -> PathBuf {
        self.root.join("config/cortexkit/daemon.jsonc")
    }

    fn started(&self, module: &str) -> Option<(rustix::process::Pid, BTreeMap<String, String>)> {
        let text = fs::read_to_string(self.root.join(module)).ok()?;
        let environment: BTreeMap<_, _> = text
            .lines()
            .filter_map(|line| line.split_once('='))
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect();
        let pid = rustix::process::Pid::from_raw(environment["PID"].parse().unwrap())?;
        Some((pid, environment))
    }

    /// The variables of the process that runs now, or of its successor if `after`
    /// has ended.
    fn environment(
        &mut self,
        module: &str,
        after: Option<rustix::process::Pid>,
    ) -> (rustix::process::Pid, BTreeMap<String, String>) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(started) = self.started(module).filter(|(pid, _)| Some(*pid) != after) {
                return started;
            }
            assert!(
                self.child.try_wait().unwrap().is_none(),
                "the service has ended"
            );
            assert!(Instant::now() < deadline, "{module} didn't start");
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn restart(&mut self, module: &str) -> BTreeMap<String, String> {
        let (pid, _) = self.environment(module, None);
        rustix::process::kill_process_group(pid, rustix::process::Signal::KILL).unwrap();
        self.environment(module, Some(pid)).1
    }
}

#[test]
fn each_module_start_takes_the_proxy_from_the_settings() {
    let mut service = Service::start();
    // Without the setting, a module inherits what the service has.
    let (_, before) = service.environment("plain", None);
    assert_eq!(before["HTTPS_PROXY"], "http://shell.example:1");
    assert_eq!(before["ALL_PROXY"], "http://shell.example:1");
    assert!(!before.contains_key("HTTP_PROXY"));

    fs::write(
        service.settings(),
        json!({"proxy":{"address":"http://proxy.example:8080", "direct":["intranet.example"]}})
            .to_string(),
    )
    .unwrap();
    let plain = service.restart("plain");
    for name in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"] {
        assert_eq!(plain[name], "http://proxy.example:8080", "{name}");
    }
    for name in ["NO_PROXY", "no_proxy"] {
        assert_eq!(
            plain[name], "localhost,127.0.0.1,::1,.local,intranet.example",
            "{name}"
        );
    }
    for name in ["ALL_PROXY", "all_proxy"] {
        assert!(!plain.contains_key(name), "{name}");
    }

    let own = service.restart("own");
    assert_eq!(own["HTTPS_PROXY"], "http://own.example:1");
    assert!(!own.contains_key("https_proxy"));
    assert_eq!(own["HTTP_PROXY"], "http://proxy.example:8080");
    service.restart("plain");
    service.restart("own");

    let log = subc_log(&service);
    let said = "modules get the proxy from the service's settings at their start";
    assert_eq!(log.matches(said).count(), 1, "{log}");
    assert!(log.contains("http://proxy.example:8080"), "{log}");
}

fn subc_log(service: &Service) -> String {
    let mut text = String::new();
    let mut folders = vec![service.root.join("data")];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
            } else if path
                .extension()
                .is_some_and(|ending| ending == "log" || ending == "jsonl")
            {
                text.push_str(&String::from_utf8_lossy(&fs::read(path).unwrap()));
            }
        }
    }
    text
}
