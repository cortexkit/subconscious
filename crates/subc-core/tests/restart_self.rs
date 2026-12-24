#![cfg(unix)]
#![forbid(unsafe_code)]

//! The real service restarts a module that asks for it with
//! `module.restart_self`, and shows the settings that the module declares only
//! since then. The module is this test program, started by the service.

use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Child, Stdio},
    time::{Duration, Instant},
};
use subc_client_rs::{
    async_trait,
    config::{ConfigDeclareRequest, ConfigReviewReply, ConfigReviewRequest, ConfigView},
    ConsumerOptions, HandlerOutcome, ModuleHandler, RequestCtx, ServeOptions, SubcConsumer,
    RESTART_SELF_DECLARATION_CHANGED,
};
use subc_protocol::manifest::ModuleManifest;

const ID: &str = "takes-add-ons";
const ROOT: &str = "RESTART_SELF_TEST_ROOT";

/// Declares the setting `base`, and one more for every installed add-on.
struct Module(PathBuf);

#[async_trait]
impl ModuleHandler for Module {
    async fn handle(&self, _: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
        HandlerOutcome::Response(body)
    }

    fn config_declaration(&self) -> Option<ConfigDeclareRequest> {
        let switch = |text: &str| {
            json!({"type": "boolean", "description": text, "default": true,
                "x-ck-apply": "live", "x-ck-layers": ["user"]})
        };
        let mut properties = json!({"base": switch("The module's own switch")});
        for addon in fs::read_to_string(self.0.join("add-ons"))
            .unwrap_or_default()
            .lines()
        {
            properties[addon] = switch("Switches the add-on off");
        }
        Some(ConfigDeclareRequest::new(
            json!({"$schema": "https://json-schema.org/draft/2020-12/schema", "type": "object",
                "properties": properties, "unevaluatedProperties": false}),
            self.0
                .join(format!("config/cortexkit/{ID}.jsonc"))
                .to_str()
                .unwrap(),
            vec![],
        ))
    }

    async fn config_review(&self, _: ConfigReviewRequest) -> ConfigReviewReply {
        ConfigReviewReply::new(vec![], vec![])
    }

    async fn config_apply(&self, _: ConfigView) -> Result<(), Vec<String>> {
        Ok(())
    }
}

/// Runs the module that the service starts from this test program. It checks
/// nothing when it runs as an ordinary test.
#[test]
fn module_process() {
    let Some(root) = std::env::var_os(ROOT).map(PathBuf::from) else {
        return;
    };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let (handle, serving) = ServeOptions::default()
            .serve_from_env_with_handle(
                ModuleManifest::builder(ID, "1.0.0").build(),
                Module(root.clone()),
            )
            .await
            .unwrap()
            .expect("started by the service");
        tokio::spawn(async move {
            // A person installs an add-on while the module runs.
            while !root.join("install").exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            if !root.join("add-ons").exists() {
                fs::write(root.join("add-ons"), "weather\n").unwrap();
                // The service may end this process before the answer is used,
                // so the test looks at what the service did.
                let _ = handle.restart_self(RESTART_SELF_DECLARATION_CHANGED).await;
            }
        });
        serving.await.unwrap();
    });
}

struct Service {
    root: cortexkit_test_support::ScratchDir,
    child: Child,
}

impl Drop for Service {
    fn drop(&mut self) {
        if let Some(pid) = rustix::process::Pid::from_raw(self.child.id() as i32) {
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.child.try_wait().ok().flatten().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        if std::thread::panicking() {
            let logs = fs::read_dir(self.root.join("data/cortexkit/run/logs"));
            let logs = logs.into_iter().flatten().flatten().map(|log| log.path());
            for log in logs.chain([self.root.join("service.log")]) {
                let text = fs::read(&log).unwrap_or_default();
                eprintln!("{}:\n{}", log.display(), String::from_utf8_lossy(&text));
            }
        }
    }
}

impl Service {
    fn start() -> Self {
        let root = cortexkit_test_support::ScratchDir::new("restart-self");
        for name in ["home", "runtime", "config/cortexkit", "data", "authority"] {
            fs::create_dir_all(root.join(name)).unwrap();
        }
        fs::write(
            root.join("config/cortexkit/subc.jsonc"),
            json!({"version": 1, "port": 0, "modules": {ID: {
                "program": std::env::current_exe().unwrap(),
                // The service adds its own arguments, which the test program
                // refuses as options.
                "args": ["--exact", "module_process", "--nocapture", "--"],
                "env": {ROOT: root.path()},
            }}})
            .to_string(),
        )
        .unwrap();
        let mut command = cortexkit_test_support::dev_command(
            cortexkit_test_support::ckdev_binary(env!("CARGO_BIN_EXE_ck-subc")),
        );
        let child = command
            .arg("--config-store-root")
            .arg(root.join("authority"))
            .env("HOME", root.join("home"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_RUNTIME_DIR", root.join("runtime"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("SUBC_CONNECTION_FILE", connection(root.path()))
            .env("SUBC_PORT", "0")
            .env("SUBC_CGROUP_PLACEMENT", "disabled")
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .env_remove(subc_protocol::SUBC_MODULE_ID_ENV)
            .env_remove(subc_protocol::SUBC_LAUNCH_NONCE_ENV)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(fs::File::create(root.join("service.log")).unwrap())
            .spawn()
            .unwrap();
        Self { root, child }
    }
}

fn connection(root: &Path) -> PathBuf {
    root.join("runtime/subc-connection.json")
}

async fn until<T, F: std::future::Future<Output = Option<T>>>(
    what: &str,
    mut read: impl FnMut() -> F,
) -> T {
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        if let Some(value) = read().await {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The settings blocks that the service knows of the module.
async fn blocks(consumer: &SubcConsumer) -> Option<Vec<String>> {
    let schema: Value = consumer.config_schema(ID).await.ok()?.schema;
    let mut names: Vec<_> = schema["properties"].as_object()?.keys().cloned().collect();
    names.sort();
    Some(names)
}

#[tokio::test]
async fn a_module_that_declares_more_after_its_restart() {
    let service = Service::start();
    until("the service", || async {
        connection(service.root.path()).exists().then_some(())
    })
    .await;
    let consumer =
        SubcConsumer::connect_local(&connection(service.root.path()), ConsumerOptions::default())
            .await
            .unwrap();
    assert_eq!(until("the settings", || blocks(&consumer)).await, ["base"]);

    fs::write(service.root.join("install"), "").unwrap();
    until("the new settings", || async {
        (blocks(&consumer).await? == ["base", "weather"]).then_some(())
    })
    .await;

    let list = consumer.supervisor_list().await.unwrap();
    let module = list.modules.iter().find(|m| m.module_id == ID).unwrap();
    assert_eq!(module.spawn_generation, Some(2));
    assert_eq!(module.restart_count, Some(0), "it isn't a crash");
    assert_eq!(module.state, "running");
    let terminals = consumer.supervisor_terminals(ID).await.unwrap();
    let terminals = serde_json::to_string(&terminals).unwrap();
    assert!(
        terminals.contains("the module asked for this restart")
            && terminals.contains("declaration_changed"),
        "{terminals}"
    );
}
