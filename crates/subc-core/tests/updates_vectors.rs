#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use base64::{engine::general_purpose::STANDARD, Engine as _};
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use subc_control::{AppPlaceReason, UpgradeCheckReport};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    process::Command,
};

const PLATFORM: &str = "linux-x64";
const NOW: u64 = 1_000_000_000;
const SIGNED_AT: u64 = NOW - 1;
const STALE_AT: u64 = NOW - 8 * 24 * 60 * 60 * 1000;
const CORE_COMPANIONS: &[&str] = &[
    "ck-subc",
    "ck-subc-mcp",
    "ck-script-runner-bun",
    "ck-script-runner-python",
    "ck-nats-engine",
    "ck-nats-server",
    "ck-bus",
];

fn release(tag: &str, version: &str, assets: &[(&str, &str, Option<&str>)]) -> Value {
    let assets: BTreeMap<_, _> = assets
        .iter()
        .map(|&(label, digest, reports)| {
            // The archive URLs are signed, so they cannot depend on the listener port.
            let url = format!("http://127.0.0.1:1/{label}.zip");
            (
                label,
                json!({"url": url, "sha256": digest.repeat(32), "bytes": 1, "reports": reports}),
            )
        })
        .collect();
    json!({"release": tag, "version": version, "assets": {PLATFORM: assets}})
}

fn index_bytes(generated_at_ms: u64) -> Vec<u8> {
    let mut core = vec![("ck", "ff", Some("2.0.0"))];
    core.extend(
        CORE_COMPANIONS
            .iter()
            .map(|&name| (name, "22", Some("1.0.0"))),
    );
    let mut aft = release("aft-v2.0.0", "2.0.0", &[("ck-aft", "aa", Some("2.0.0"))]);
    aft["repository"] = json!("cortexkit/aft");
    let app = "alfonso-desktop";
    let mut desktop = release("desktop-v1.2.3", "1.2.3", &[(app, "ee", None)]);
    desktop["assets"][PLATFORM][app]["executable_sha256"] = json!("77".repeat(32));
    serde_json::to_vec(&sorted_keys(json!({
        "schema": 1,
        "channel": "alpha",
        "generated_at_ms": generated_at_ms,
        "components": {
            "core": release("subc-core-v2.0.0", "2.0.0", &core),
            "aft": aft,
            "claustrum": release("claustrum-v2.0.0", "2.0.0", &[
                ("ck-claustrum", "33", Some("2.0.0")), ("ck-auth", "44", Some("2.0.0")),
            ]),
            "basal": release("basal-v2.0.0", "2.0.0", &[
                ("ck-basal", "55", Some("2.0.0")), ("ck-basal-worker", "66", Some("2.0.0")),
            ]),
            "cerebellum": release("cerebellum-v1.0.0", "1.0.0", &[
                ("ck-cerebellum", "88", Some("1.0.0")), ("ck-cerebellum-extension", "99", None),
            ]),
            app: desktop,
            "plexus": release("plexus-v2.0.0", "2.0.0", &[
                ("ck-plexus", "aa", Some("2.0.0")), ("ck-plexus-admin", "bb", None),
                ("ck-plexus-catalog", "cc", None),
            ]),
        }
    })))
    .unwrap()
}

/// The index is signed, so its bytes must not depend on whether workspace
/// feature unification turns on serde_json's `preserve_order`. Rebuilding
/// every object with its keys in sorted order gives the same bytes either way.
fn sorted_keys(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let sorted: BTreeMap<String, Value> = map
                .into_iter()
                .map(|(key, value)| (key, sorted_keys(value)))
                .collect();
            Value::Object(sorted.into_iter().collect())
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sorted_keys).collect()),
        other => other,
    }
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

async fn serve_index(
    listener: TcpListener,
    responses: BTreeMap<&str, (Vec<u8>, String)>,
    requests: Arc<Mutex<Vec<String>>>,
) {
    loop {
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(stream);
        let mut line = String::new();
        stream.read_line(&mut line).await.unwrap();
        let path = line.split_whitespace().nth(1).unwrap().to_owned();
        requests.lock().unwrap().push(path.clone());
        loop {
            line.clear();
            if stream.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                break;
            }
        }
        let stream = stream.get_mut();
        if let Some((body, signature)) = responses.get(path.as_str()) {
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\nX-CortexKit-Signature-Ed25519: {signature}\r\n\r\n",
                body.len()
            );
            stream.write_all(headers.as_bytes()).await.unwrap();
            stream.write_all(body).await.unwrap();
        } else {
            stream
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
        }
    }
}

struct Install {
    root: PathBuf,
    data: PathBuf,
    ck: PathBuf,
    inventory: Vec<Value>,
}

impl Install {
    fn new(root: &Path, name: &str, update_core: bool) -> Self {
        let root = root.join(name);
        let data = root.join("data/cortexkit");
        fs::create_dir_all(data.join("bin")).unwrap();
        for dir in ["home", "tmp", "run", "config"] {
            fs::create_dir(root.join(dir)).unwrap();
        }
        let ck = fs::canonicalize(env!("CARGO_BIN_EXE_ck-under-test")).unwrap();
        let mut install = Self {
            root,
            data,
            ck,
            inventory: Vec::new(),
        };
        let (version, digest) = if update_core {
            ("1.0.0", "11")
        } else {
            ("2.0.0", "ff")
        };
        install
            .inventory
            .push(placement(&install.ck, version, digest));
        for label in CORE_COMPANIONS {
            install.place(&format!("bin/{label}"), "1.0.0", "22");
        }
        install
    }

    fn place(&mut self, relative: &str, version: &str, digest: &str) {
        let path = self.data.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "fixed installed file\n").unwrap();
        self.inventory.push(placement(&path, version, digest));
    }

    fn desktop(&mut self) {
        let app = cortexkit_release_index::linux::LINUX_APP_ID;
        self.place(&format!("apps/{app}/{app}"), "1.2.3", "ee");
    }

    /// The desktop app one version behind the index.
    fn older_desktop(&mut self) {
        let app = cortexkit_release_index::linux::LINUX_APP_ID;
        self.place(&format!("apps/{app}/{app}"), "1.2.0", "dd");
    }

    /// The version that the index names, kept until the app is closed.
    fn waiting_desktop(&self) {
        let sha256 = "ee".repeat(32);
        let folder = self.data.join("setup/app-next").join(&sha256);
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("app.zip"), "fixed archive\n").unwrap();
        let record = json!({
            "version": "1.2.3", "target": PLATFORM, "archive_sha256": sha256,
            "index_pair_sha256": "ab".repeat(32), "verified_at_ms": NOW - 5,
        });
        fs::write(folder.join("app.json"), record.to_string()).unwrap();
    }

    fn app_placement(&self, state: &str, error: Value) {
        let result = json!({
            "version": "1.2.3", "sha256": "ee".repeat(32), "state": state,
            "reason": null, "at_ms": NOW - 4, "error": error,
        });
        fs::create_dir_all(self.data.join("setup")).unwrap();
        fs::write(
            self.data.join("setup/app-placement.json"),
            result.to_string(),
        )
        .unwrap();
    }

    async fn report(
        &self,
        url: &str,
        public_key: &str,
        held: bool,
    ) -> (UpgradeCheckReport, Vec<u8>) {
        fs::write(
            self.data.join("installer-manifest.json"),
            serde_json::to_vec(&json!({
                "schema_version": 1, "platform": PLATFORM, "mutations": self.inventory,
            }))
            .unwrap(),
        )
        .unwrap();
        let mut ck = Command::new(&self.ck);
        ck.args(["--json", "upgrade", "--check", "--report", "--subc"])
            // No connection file: the real catalog lookup deterministically falls back to empty.
            .arg(self.root.join("no-daemon.json"))
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("LC_ALL", "C")
            .env("HOME", self.root.join("home"))
            .env("TMPDIR", self.root.join("tmp"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_RUNTIME_DIR", self.root.join("run"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env(
                "CK_UPDATE_CACHE_PATH",
                self.root.join("update-metadata.json"),
            )
            .env("CK_RELEASE_INDEX_URL", url)
            .env("CK_TEST_RELEASE_INDEX_PUBKEY", public_key)
            .env("CK_TEST_UPGRADE_NOW_MS", NOW.to_string())
            .env("CK_TEST_NO_DESKTOP_SESSION", "1")
            .env(
                "CK_TEST_SETUP_MODULES",
                "aft,basal,cerebellum,claustrum,plexus",
            )
            .kill_on_drop(true);
        if held {
            ck.env("CK_TEST_AUTH_VERSION", "version unknown")
                .env("CK_TEST_BASAL_WORKER_VERSION", "version unknown");
        }
        let output = tokio::time::timeout(Duration::from_secs(30), ck.output())
            .await
            .expect("ck timed out")
            .unwrap();
        assert!(
            output.status.success() && output.stderr.is_empty(),
            "{output:?}"
        );
        let raw = String::from_utf8(output.stdout).unwrap();
        let bytes = raw
            .replace(self.data.to_str().unwrap(), "<DATA_ROOT>")
            .replace(url, "<INDEX_URL>")
            .into_bytes();
        let report: UpgradeCheckReport = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(report.checked_at_ms, NOW);
        (report, bytes)
    }
}

fn placement(path: &Path, version: &str, digest: &str) -> Value {
    json!({"kind": "binary-placement", "path": path, "version": version,
           "archive_sha256": digest.repeat(32)})
}

fn assert_rows(report: &UpgradeCheckReport, expected: &[(&str, &str, &str, Option<&str>)]) {
    assert!(report.index.reason.is_none(), "{report:?}");
    assert_eq!(report.index.signed_at_ms, Some(SIGNED_AT));
    assert!(report.plan_digest.is_some());
    let rows: Vec<_> = report
        .updates
        .iter()
        .map(|row| {
            (
                row.id.as_str(),
                row.to.as_str(),
                row.finish.as_str(),
                row.notes_url.as_deref(),
            )
        })
        .collect();
    assert_eq!(rows, expected, "{report:?}");
}

fn assert_unavailable(report: &UpgradeCheckReport, code: &str, signed_at: Option<u64>) {
    assert_eq!(
        report
            .index
            .reason
            .as_ref()
            .map(|reason| reason.code.as_str()),
        Some(code),
        "{report:?}"
    );
    assert_eq!(report.index.signed_at_ms, signed_at);
    assert!(report.plan_digest.is_none() && report.updates.is_empty() && report.held.is_empty());
}

async fn record(root: &Path) -> BTreeMap<&'static str, Vec<u8>> {
    let index = index_bytes(SIGNED_AT);
    let key = SigningKey::from_bytes(&[0x42; 32]);
    let signature = key.sign(&index).to_bytes();
    let stale = index_bytes(STALE_AT);
    let stale_signature = key.sign(&stale).to_bytes();
    let public_key = STANDARD.encode(key.verifying_key().as_bytes());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let url = format!("http://{address}/index.json");
    let stale_url = format!("http://{address}/stale.json");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let server = tokio::spawn(serve_index(
        listener,
        BTreeMap::from([
            ("/index.json", (index, STANDARD.encode(signature))),
            ("/stale.json", (stale, STANDARD.encode(stale_signature))),
        ]),
        requests.clone(),
    ));
    let mut vectors = BTreeMap::new();

    let mut chrome = Install::new(root, "chrome-extension-pending", false);
    chrome.place("bin/ck-cerebellum", "1.0.0", "88");
    let (report, bytes) = chrome.report(&url, &public_key, false).await;
    assert!(report.updates.is_empty());
    assert_eq!(report.extra["still_to_do"][0]["code"], "chrome_extension");
    // Apps show this sentence, so it names no command.
    assert!(!report.extra["still_to_do"][0]["sentence"]
        .as_str()
        .unwrap()
        .contains("ck "));
    vectors.insert("ck-chrome-extension-pending.json", bytes);

    let expected_rows = [
        (
            "aft",
            "2.0.0",
            "module_restart",
            Some("https://github.com/cortexkit/aft/releases/tag/aft-v2.0.0"),
        ),
        ("core", "2.0.0", "service_restart", None),
    ];
    let mut mixed = Install::new(root, "mixed", true);
    mixed.place("bin/ck-aft", "1.0.0", "11");
    let (report, bytes) = mixed.report(&url, &public_key, false).await;
    assert_rows(&report, &expected_rows);
    assert!(report.unmanaged.is_empty());
    vectors.insert("ck-service-and-module.json", bytes);

    let mut hand_built = Install::new(root, "hand-built-service", false);
    hand_built.place("bin/ck-aft", "1.0.0", "11");
    let service = hand_built.data.join("bin/ck-subc");
    fs::write(&service, "#!/bin/sh\n[ \"$1\" = --build-info ] && echo '{\"core_version\":\"1.0.0\",\"build_git_sha\":null}'\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&service, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let (report, _) = hand_built.report(&url, &public_key, false).await;
    assert_rows(&report, &expected_rows[..1]);
    let row = hand_built
        .inventory
        .iter_mut()
        .find(|row| row["path"] == json!(service))
        .unwrap();
    *row = placement(&service, "1.0.0", "11");
    let (report, bytes) = hand_built.report(&url, &public_key, false).await;
    assert_unavailable(&report, "service_not_installed_by_setup", Some(SIGNED_AT));
    vectors.insert("ck-service-not-installed-by-setup.json", bytes);

    mixed.desktop();
    fs::write(
        mixed.data.join("bin/ck-fusiform"),
        "not owned or executed\n",
    )
    .unwrap();
    let (report, bytes) = mixed.report(&url, &public_key, false).await;
    assert_rows(&report, &expected_rows);
    assert_eq!(report.unmanaged.len(), 1);
    assert_eq!(report.unmanaged[0].id, "ck-fusiform");
    vectors.insert("ck-mixed.json", bytes);

    let (stale, bytes) = mixed.report(&stale_url, &public_key, false).await;
    assert_unavailable(&stale, "index_stale", Some(STALE_AT));
    assert_eq!(stale.app, report.app);
    assert_eq!(stale.unmanaged, report.unmanaged);
    vectors.insert("ck-index-stale.json", bytes);

    let mut refused = Install::new(root, "refused", false);
    refused.place("bin/ck-claustrum", "1.0.0", "11");
    fs::write(refused.data.join("bin/ck-auth"), "not owned or executed\n").unwrap();
    let (report, bytes) = refused.report(&url, &public_key, false).await;
    assert_unavailable(&report, "check_refused", None);
    assert_eq!(report.unmanaged.len(), 1);
    assert_eq!(report.unmanaged[0].id, "ck-auth");
    vectors.insert("ck-ownership-refused.json", bytes);

    let mut held = Install::new(root, "held", false);
    for label in ["ck-basal", "ck-basal-worker", "ck-claustrum", "ck-auth"] {
        held.place(&format!("bin/{label}"), "1.0.0", "11");
    }
    let (report, bytes) = held.report(&url, &public_key, true).await;
    assert_rows(&report, &[("claustrum", "2.0.0", "module_restart", None)]);
    assert_eq!(report.updates[0].from.as_deref(), Some("1.0.0"));
    assert_eq!(
        report
            .held
            .iter()
            .map(|item| (item.id.as_str(), item.code.as_str()))
            .collect::<Vec<_>>(),
        [
            ("basal", "version_unknown"),
            ("claustrum", "version_unknown")
        ]
    );
    vectors.insert("ck-held.json", bytes);

    let mut current = Install::new(root, "current", false);
    current.desktop();
    let (report, bytes) = current.report(&url, &public_key, false).await;
    assert_rows(&report, &[]);
    assert_eq!(report.app.unwrap().installed.as_deref(), Some("1.2.3"));
    vectors.insert("ck-current.json", bytes);

    let mut plexus = Install::new(root, "plexus", false);
    plexus.place("bin/ck-plexus", "1.0.0", "11");
    plexus.place("bin/ck-plexus-admin", "1.0.0", "bb");
    let catalog = plexus.data.join("plexus/catalog");
    fs::create_dir_all(&catalog).unwrap();
    plexus
        .inventory
        .push(json!({"kind": "plexus-catalog", "path": catalog,
        "archive_sha256": "cc".repeat(32), "tree_sha256": sha256(b"")}));
    let (report, bytes) = plexus.report(&url, &public_key, false).await;
    assert_rows(&report, &[("plexus", "2.0.0", "module_restart", None)]);
    // Spell out the RFC 8785 canonical JSON preimage independently of the
    // production encoder. The current catalog is refreshed by the program update.
    let preimage = format!(concat!(
        r#"{{"rows":[{{"finish":"module_restart","from":"1.0.0","id":"plexus","targets":["#,
        r#"{{"label":"ck-plexus","sha256":"{}"}},{{"label":"ck-plexus-admin","sha256":"{}"}},"#,
        r#"{{"label":"ck-plexus-catalog","sha256":"{}"}}],"to":"2.0.0"}}],"schema":"ck.upgrade.plan/v2"}}"#,
    ), "aa".repeat(32), "bb".repeat(32), "cc".repeat(32)).into_bytes();
    assert_eq!(
        report.plan_digest.as_deref(),
        Some(sha256(&preimage).as_str())
    );
    vectors.insert("ck-plan-digest.json", bytes);
    vectors.insert("ck-plan-preimage.json", preimage);

    let mut app = Install::new(root, "app", false);
    app.older_desktop();
    let (report, bytes) = app.report(&url, &public_key, false).await;
    assert_rows(
        &report,
        &[("alfonso-desktop", "1.2.3", "app_restart", None)],
    );
    let observed = report.app.as_ref().unwrap();
    assert!(observed.staged.is_none() && !observed.restart_needed);
    assert!(report.app_placement().is_none());
    vectors.insert("ck-app-update.json", bytes);

    // Nothing is left to download, so the app has no row while its new version
    // waits.
    app.waiting_desktop();
    app.app_placement("waiting", Value::Null);
    let (report, bytes) = app.report(&url, &public_key, false).await;
    assert_rows(&report, &[]);
    let observed = report.app.as_ref().unwrap();
    assert_eq!(observed.installed.as_deref(), Some("1.2.0"));
    assert_eq!(observed.staged.as_ref().unwrap().version, "1.2.3");
    assert!(observed.restart_needed);
    let reason = |report: &UpgradeCheckReport| report.app_placement().unwrap().reason;
    assert_eq!(reason(&report), None);
    vectors.insert("ck-app-waiting.json", bytes);

    // The app is open: it holds its lock.
    let lock = app.root.join("home/.config/Alfonso/running.lock");
    fs::create_dir_all(lock.parent().unwrap()).unwrap();
    let held = fs::File::create(&lock).unwrap();
    held.try_lock().unwrap();
    let (report, bytes) = app.report(&url, &public_key, false).await;
    assert_eq!(reason(&report), Some(AppPlaceReason::AppRunning));
    vectors.insert("ck-app-waiting-app_running.json", bytes);
    drop(held);

    // A link in its place says nothing about the app.
    fs::rename(&lock, lock.with_file_name("other.lock")).unwrap();
    std::os::unix::fs::symlink("other.lock", &lock).unwrap();
    let (report, bytes) = app.report(&url, &public_key, false).await;
    assert_eq!(reason(&report), Some(AppPlaceReason::AppStateUnknown));
    vectors.insert("ck-app-waiting-app_state_unknown.json", bytes);

    app.app_placement(
        "failed",
        json!({"code": "place_failed", "message": "the technical cause"}),
    );
    let (report, bytes) = app.report(&url, &public_key, false).await;
    assert!(report.app.as_ref().unwrap().restart_needed);
    vectors.insert("ck-app-place-failed.json", bytes);

    current.app_placement("placed", Value::Null);
    let (report, bytes) = current.report(&url, &public_key, false).await;
    assert!(!report.app.as_ref().unwrap().restart_needed);
    assert_eq!(report.app_placement().unwrap().version, "1.2.3");
    vectors.insert("ck-app-placed.json", bytes);

    assert_eq!(
        *requests.lock().unwrap(),
        [
            "/index.json", // Current program beside a missing extension.
            "/index.json",
            "/index.json",
            "/index.json", // Hand-built service, with only a module to replace.
            "/index.json", // Now the list would replace the service as well.
            "/stale.json",
            "/index.json",
            "/index.json",
            "/index.json",
            "/index.json",
            "/index.json",
            "/index.json",
            "/index.json",
            "/index.json",
            "/index.json"
        ]
    );
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    vectors
}

#[tokio::test]
async fn updates_ck_vectors_match_recordings() {
    let first = TempDir::new().unwrap();
    let second = TempDir::new().unwrap();
    let first = record(first.path()).await;
    let second = record(second.path()).await;
    let dir = std::env::var_os("UPDATE_CK_GOLDEN_DIR").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/updates-v1"),
        PathBuf::from,
    );
    let update = std::env::var_os("UPDATE_GOLDEN").as_deref() == Some("1".as_ref());
    let sums = if update {
        String::new()
    } else {
        fs::read_to_string(dir.join("SHA256SUMS")).unwrap()
    };
    for (name, bytes) in first {
        assert_eq!(
            bytes, second[name],
            "different scratch roots changed {name}"
        );
        let path = dir.join(name);
        if update {
            fs::write(&path, bytes).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        } else {
            let recorded = fs::read(path).unwrap();
            // As text, so that a failure can be read.
            assert_eq!(
                String::from_utf8_lossy(&bytes),
                String::from_utf8_lossy(&recorded),
                "changed {name}"
            );
            let entries: Vec<_> = sums
                .lines()
                .filter(|line| line.ends_with(&format!("  {name}")))
                .collect();
            assert_eq!(
                entries,
                [format!("{}  {name}", sha256(&bytes))],
                "checksum for {name}"
            );
        }
    }
}
