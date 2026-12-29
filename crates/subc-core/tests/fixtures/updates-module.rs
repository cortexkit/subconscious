#![forbid(unsafe_code)]

//! A supervised module whose version and settings schema come from bytes
//! appended to its own program file, so one build gives a test an "old" and a
//! "new" release of the same module that differ only in those bytes.
//!
//! The appended text is `\n#updates-module {json}\n` with these members:
//! `name` and `version` (what `--version` and the manifest report) and
//! `settings` (`none`, `old` or `new`). The new settings have one more, and
//! another built-in value for `pace`. With `broken` instead, the module ends as
//! soon as the service starts it. While a file `<module id>.deaf` lies in the
//! settings folder, the module never says that it has taken its settings.

#[cfg(not(target_os = "macos"))]
use std::{
    fs,
    io::{Read, Seek, SeekFrom},
};
use std::{path::PathBuf, sync::Mutex, time::Duration};

use serde_json::{json, Value};
use subc_client_rs::{
    async_trait,
    config::{ConfigDeclareRequest, ConfigReviewReply, ConfigReviewRequest, ConfigView},
    HandlerOutcome, HealthReport, ModuleHandler, RequestCtx, ServeOptions,
};
use subc_protocol::manifest::{Concurrency, ModuleManifest, ProviderRole};

#[cfg(not(target_os = "macos"))]
const MARK: &str = "\n#updates-module ";
#[cfg(not(target_os = "macos"))]
const TAIL: u64 = 4096;

/// On macOS bytes after the end of a program would break its signature, so the
/// release is part of the signature's identifier, in hexadecimal digits.
#[cfg(target_os = "macos")]
fn release() -> Value {
    let image = std::fs::read(std::env::current_exe().expect("the running program"))
        .expect("read the running program");
    // The signature is at the end.
    let end = String::from_utf8_lossy(&image[image.len().saturating_sub(4 << 20)..]);
    let (_, release) = end
        .rsplit_once("updates-module.")
        .expect("the test signs this program with a release");
    let digits: Vec<_> = release.bytes().take_while(u8::is_ascii_hexdigit).collect();
    let release: Vec<u8> = digits
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect();
    serde_json::from_slice(&release).expect("release JSON")
}

/// Reads the running image, not the path it was started from: the path may
/// already name a newer release.
#[cfg(not(target_os = "macos"))]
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
            Some("small") => {}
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
        if self
            .settings_folder
            .join(format!("{}.deaf", self.id))
            .exists()
        {
            std::future::pending::<()>().await;
        }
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
    if release["settings"] == "broken" {
        std::process::exit(1);
    }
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
