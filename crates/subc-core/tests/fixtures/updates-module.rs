#![forbid(unsafe_code)]

//! A supervised module whose version and settings schema come from bytes
//! appended to its own program file, so one build gives a test an "old" and a
//! "new" release of the same module that differ only in those bytes.
//!
//! The appended text is `\n#updates-module {json}\n` with these members:
//! `name` and `version` (what `--version` and the manifest report) and
//! `settings` (`none`, `old` or `new`). The new settings have one more, and
//! another built-in value for `pace`.

use std::{
    fs,
    io::{Read, Seek, SeekFrom},
    path::PathBuf,
    sync::Mutex,
    time::Duration,
};

use serde_json::{json, Value};
use subc_client_rs::{
    async_trait,
    config::{ConfigDeclareRequest, ConfigReviewReply, ConfigReviewRequest, ConfigView},
    HandlerOutcome, HealthReport, ModuleHandler, RequestCtx, ServeOptions,
};
use subc_protocol::manifest::{Concurrency, ModuleManifest, ProviderRole};

const MARK: &str = "\n#updates-module ";
const TAIL: u64 = 4096;

/// Reads the running image, not the path it was started from: the path may
/// already name a newer release.
fn release() -> Value {
    let mut image = fs::File::open("/proc/self/exe").expect("open the running program");
    let length = image.metadata().expect("program length").len();
    image
        .seek(SeekFrom::Start(length.saturating_sub(TAIL)))
        .expect("seek to the appended release");
    let mut tail = Vec::new();
    image.read_to_end(&mut tail).expect("read the release");
    let tail = String::from_utf8_lossy(&tail);
    let (_, release) = tail
        .rsplit_once(MARK)
        .expect("the test appends a release to this program");
    serde_json::from_str(release.trim()).expect("release JSON")
}

struct Module {
    id: String,
    release: Value,
    settings_folder: PathBuf,
    view: Mutex<Option<Value>>,
    /// The values this process got first.
    first: Mutex<Option<Value>>,
}

#[async_trait]
impl ModuleHandler for Module {
    async fn handle(&self, _: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
        if body == b"crash" {
            tokio::spawn(async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                std::process::exit(23);
            });
        }
        HandlerOutcome::Response(
            json!({
                "pid": std::process::id(),
                "version": self.release["version"],
                "settings": *self.view.lock().unwrap(),
                "first_settings": *self.first.lock().unwrap(),
            })
            .to_string()
            .into_bytes(),
        )
    }

    fn config_declaration(&self) -> Option<ConfigDeclareRequest> {
        let setting = |default: Value, kind: &str, text: &str| {
            json!({"type": kind, "description": text, "default": default,
                "x-ck-apply": "live", "x-ck-layers": ["user"]})
        };
        let mut properties = json!({"limit": setting(json!(1), "integer", "How many")});
        match self.release["settings"].as_str() {
            Some("old") => properties["pace"] = setting(json!(60), "integer", "How fast"),
            Some("new") => {
                properties["pace"] = setting(json!(30), "integer", "How fast");
                properties["added"] = setting(json!("fresh"), "string", "New in this release");
            }
            _ => return None,
        }
        Some(ConfigDeclareRequest::new(
            json!({"$schema": "https://json-schema.org/draft/2020-12/schema", "type": "object",
                "properties": properties, "unevaluatedProperties": false}),
            self.settings_folder
                .join(format!("{}.jsonc", self.id))
                .to_str()
                .expect("UTF-8 settings path"),
            vec![],
        ))
    }

    async fn config_review(&self, _: ConfigReviewRequest) -> ConfigReviewReply {
        ConfigReviewReply::new(vec![], vec![])
    }

    async fn config_apply(&self, view: ConfigView) -> Result<(), Vec<String>> {
        self.first
            .lock()
            .unwrap()
            .get_or_insert_with(|| view.effective.clone());
        *self.view.lock().unwrap() = Some(view.effective);
        Ok(())
    }

    async fn health(&self) -> HealthReport {
        HealthReport::ok()
    }
}

fn main() {
    let release = release();
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!(
            "{} {}",
            release["name"].as_str().unwrap(),
            release["version"].as_str().unwrap()
        );
        return;
    }
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(serve(release));
}

async fn serve(release: Value) {
    let id = std::env::var("SUBC_MODULE_ID").unwrap();
    let manifest = ModuleManifest::builder(&id, release["version"].as_str().unwrap())
        .hosts_third_party_code(false)
        .provides(vec![ProviderRole::ToolProvider {
            tools: vec![],
            identity_scope: vec![],
            concurrency: Concurrency::ModuleManaged,
            emits_push: false,
            sub_supervises: false,
        }])
        .build();
    let module = Module {
        id,
        release,
        settings_folder: PathBuf::from(std::env::var_os("XDG_CONFIG_HOME").unwrap())
            .join("cortexkit"),
        view: Mutex::new(None),
        first: Mutex::new(None),
    };
    let (_handle, serving) = ServeOptions::default()
        .serve_from_env_with_handle(manifest, module)
        .await
        .unwrap()
        .expect("started by the service");
    serving.await.unwrap();
}
