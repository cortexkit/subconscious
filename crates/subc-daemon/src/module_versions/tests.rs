use std::fs;
use std::future::Future as _;
#[cfg(target_os = "linux")]
use std::io::Write as _;

use cortexkit_test_support::ScratchDir;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
#[cfg(unix)]
use subc_control::ModuleProtocol;
use subc_protocol::{Frame, FrameType};

use super::*;
#[cfg(unix)]
use crate::supervise::{RestartPolicy, SupervisedModule, Supervisor};
use crate::{
    control::{control_flags, ControlHandler},
    registry::{ConnectionId, Registry},
    router::{FrameSink, RouteCtx},
};

/// A copy of /bin/sleep fails where coreutils is one multi-call binary, which picks its
/// utility from the file name. The native fixture sleeps for a numeric argument.
#[cfg(unix)]
fn sleep_program() -> PathBuf {
    crate::config_gate::program::native_fixture_for_test()
}

#[cfg(target_os = "linux")]
fn place_program(path: &Path, contents: &str) -> String {
    let staging = path.with_extension("next");
    fs::copy(sleep_program(), &staging).unwrap();
    fs::OpenOptions::new()
        .append(true)
        .open(&staging)
        .unwrap()
        .write_all(contents.as_bytes())
        .unwrap();
    fs::rename(staging, path).unwrap();
    format!("{:x}", Sha256::digest(fs::read(path).unwrap()))
}

fn mutation(kind: &str, path: &Path, component: &str, version: &str, sha256: &str) -> Value {
    json!({"kind":kind,"path":path,"component":component,"version":version,"sha256":sha256})
}

fn write_receipt(path: &Path, entries: &[Value]) {
    let staged = path.with_extension("next");
    fs::write(&staged, json!({"mutations":entries}).to_string()).unwrap();
    fs::rename(staged, path).unwrap();
}

#[cfg(unix)]
fn module(supervisor: &Supervisor, program: PathBuf, id: &str, enabled: bool) -> SupervisedModule {
    supervised(supervisor, program, id, enabled, vec!["60".into()])
}

#[cfg(unix)]
fn supervised(
    supervisor: &Supervisor,
    program: PathBuf,
    id: &str,
    enabled: bool,
    args: Vec<String>,
) -> SupervisedModule {
    supervisor
        .supervise_configured(
            ModuleSpec {
                module_id: id.into(),
                program,
                args,
                env: vec![],
                script: None,
                reserved: false,
                reserved_prefixes: vec![],
                carry_containment: false,
                protocol: ModuleProtocol::None,
                overlap: Default::default(),
            },
            enabled,
        )
        .unwrap()
}

#[cfg(unix)]
async fn running(module: &SupervisedModule) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while module.version_process().is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("module did not start");
}

async fn list(handler: &ControlHandler) -> Value {
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let ctx = RouteCtx {
        connection_id: ConnectionId::new(1),
        egress: FrameSink::new(tx),
    };
    let request = Frame::build(
        FrameType::Request,
        control_flags(),
        0,
        0,
        1,
        br#"{"op":"supervisor.list"}"#.to_vec(),
    )
    .unwrap();
    let replies = handler.handle_control_frame(&ctx, request).await.unwrap();
    assert!(
        replies.is_empty(),
        "a list returns on the connection's writer"
    );
    let reply = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("list reply deadline")
        .expect("list writer closed");
    assert_eq!(reply.header.ty, FrameType::Response, "{:?}", reply.body);
    serde_json::from_slice(&reply.body).unwrap()
}

#[cfg(unix)]
fn row<'a>(list: &'a Value, module_id: &str) -> &'a Value {
    list["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["module_id"] == module_id)
        .unwrap()
}

#[cfg(unix)]
fn no_version(row: &Value) {
    for field in ["version", "installed_version", "comes_with"] {
        assert!(row.get(field).is_none(), "{field} must be absent: {row}");
    }
}

#[test]
fn component_owners_are_not_their_own_suppliers() {
    for (module, component) in [
        ("aft", "aft"),
        ("magic-context", "mc"),
        ("thalamus-harness", "thalamus"),
    ] {
        assert_eq!(supplier(module, component), None, "{module}");
    }
    for (module, component) in [
        ("ckbus", "core"),
        ("nats-hub", "core"),
        ("subc-mcp", "core"),
        ("ck-inspect", "core"),
        ("mcp-stdio-adapter", "plexus"),
    ] {
        assert_eq!(supplier(module, component), Some(component), "{module}");
    }
}

#[test]
fn release_for_a_plain_file_requires_the_receipt_digest() {
    let root = ScratchDir::new("plain-program-versions");
    let receipt = root.join("installer-manifest.json");
    let program = root.join("program");
    fs::write(&program, b"receipt bytes").unwrap();
    let sha = format!("{:x}", Sha256::digest(b"receipt bytes"));
    write_receipt(
        &receipt,
        &[mutation(
            "binary-placement",
            &program,
            "part",
            "1.0.0",
            &sha,
        )],
    );
    let mut observer = Observer::new(receipt);
    observer.refresh_receipt();
    assert_eq!(
        observer
            .disk_release("part", &program)
            .unwrap()
            .release
            .version,
        "1.0.0"
    );
    fs::write(&program, b"different bytes").unwrap();
    assert!(observer.disk_release("part", &program).is_none());
}

#[tokio::test(start_paused = true)]
async fn refreshing_from_list_is_lazy_and_idle_polling_waits_thirty_seconds() {
    let sampled_at = Instant::now();
    let (publish, view) = View::channel(Versions {
        sampled_at: Some(sampled_at),
        ..Versions::default()
    });
    let requested = Arc::clone(&view.requested);
    let mut handler = ControlHandler::new(Arc::new(Registry::default()));
    handler.module_versions = Some(view);
    let changed = Notify::new();
    let wait = wait_for_refresh(&publish, &changed, &requested, sampled_at);
    tokio::pin!(wait);

    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(list(&handler).await["op"], "supervisor.list");
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(wait.as_mut().poll(cx).is_pending()))
            .await
    );
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(list(&handler).await["op"], "supervisor.list");
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(wait.as_mut().poll(cx).is_ready())).await
    );

    let new_sample = Instant::now();
    let wait = wait_for_refresh(&publish, &changed, &requested, new_sample);
    tokio::pin!(wait);
    tokio::time::advance(Duration::from_secs(29)).await;
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(wait.as_mut().poll(cx).is_pending()))
            .await
    );
    assert!(wait.await);
    assert_eq!(new_sample.elapsed(), Duration::from_secs(30));

    changed.notify_one();
    let new_sample = Instant::now();
    assert!(wait_for_refresh(&publish, &changed, &requested, new_sample).await);
    assert_eq!(new_sample.elapsed(), Duration::ZERO);
}

#[cfg(unix)]
#[tokio::test]
async fn app_program_versions_follow_only_the_installers_direct_link() {
    use std::os::unix::fs::symlink;

    let scratch = ScratchDir::new("supervisor-app-versions");
    let root = scratch.canonicalize().unwrap();
    let receipt = root.join("installer-manifest.json");
    let program = root.join("bin/ck-aft");
    fs::create_dir(program.parent().unwrap()).unwrap();
    let old_target = Path::new("apps/aft/Example.app/Contents/MacOS/ck-aft");
    let new_target = Path::new("apps/aft/New Name.app/Contents/MacOS/ck-aft");
    let link_to = |target: &Path| {
        let next = program.with_extension("next");
        symlink(Path::new("..").join(target), &next).unwrap();
        fs::rename(next, &program).unwrap();
    };
    for path in [old_target, new_target] {
        let file = root.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        crate::program_place::tests::copy(&sleep_program(), &file);
    }
    // Use an intact executable on macOS, where an appended marker would break its signature.
    let sha = format!(
        "{:x}",
        Sha256::digest(fs::read(root.join(old_target)).unwrap())
    );
    let place_receipt = |version| {
        write_receipt(
            &receipt,
            &[mutation("managed-binary", &program, "aft", version, &sha)],
        );
    };
    link_to(old_target);
    place_receipt("1.0.0");
    let registry = Arc::new(Registry::default());
    let handle = SupervisorHandle::new();
    let supervisor = Supervisor::new_for_test(registry.clone(), RestartPolicy::default())
        .with_handle(handle.clone());
    let app = module(&supervisor, program.clone(), "aft", true);
    running(&app).await;

    let mut observer = Observer::new(receipt.clone());
    let (publish, view) = View::channel(observer.sample(&handle));
    let mut handler = ControlHandler::new(registry).with_supervisor(handle.clone());
    handler.module_versions = Some(view);
    let first = list(&handler).await;
    assert_eq!(row(&first, "aft")["version"], "1.0.0");
    assert_eq!(
        observer.disk_release("aft", &program).unwrap().path,
        root.join(old_target)
    );

    // A replacement in the same app path must refresh the file identity even
    // when the link and receipt have not changed.
    let staged = root.join(old_target).with_extension("next");
    crate::program_place::tests::copy(&sleep_program(), &staged);
    fs::rename(staged, root.join(old_target)).unwrap();
    let reads_before = observer.reads.digest_attempts;
    observer.sample(&handle);
    assert_eq!(observer.reads.digest_attempts, reads_before + 1);

    link_to(new_target);
    place_receipt("2.0.0");
    publish
        .send(Arc::new(observer.sample(&handle)))
        .unwrap_or_else(|_| panic!("lost cache reader"));
    let waiting = list(&handler).await;
    assert_eq!(row(&waiting, "aft")["version"], "1.0.0");
    assert_eq!(row(&waiting, "aft")["installed_version"], "2.0.0");
    assert_eq!(
        observer.disk_release("aft", &program).unwrap().path,
        root.join(new_target)
    );

    app.set_enabled(false).await.unwrap();
    app.set_enabled(true).await.unwrap();
    running(&app).await;
    publish
        .send(Arc::new(observer.sample(&handle)))
        .unwrap_or_else(|_| panic!("lost cache reader"));
    let restarted = list(&handler).await;
    assert_eq!(row(&restarted, "aft")["version"], "2.0.0");
    assert!(row(&restarted, "aft").get("installed_version").is_none());

    let outside = Path::new("outside/ck-aft");
    fs::create_dir(root.join("outside")).unwrap();
    crate::program_place::tests::copy(&sleep_program(), &root.join(outside));
    link_to(outside);
    publish
        .send(Arc::new(observer.sample(&handle)))
        .unwrap_or_else(|_| panic!("lost cache reader"));
    no_version(row(&list(&handler).await, "aft"));
    // A valid first link does not give a second link permission to leave the app.
    fs::remove_file(root.join(new_target)).unwrap();
    symlink(root.join(outside), root.join(new_target)).unwrap();
    link_to(new_target);
    assert!(observer.disk_release("aft", &program).is_none());
    app.stop().await.unwrap();
}

/// The credential vault does so, because it holds secrets.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_program_that_hides_its_file_has_a_version_too() {
    let root = ScratchDir::new("hidden-version");
    let receipt = root.join("installer-manifest.json");
    let (go, log) = (root.join("go"), root.join("log"));
    let vault = root.join("ck-claustrum");
    let sha = place_program(&vault, "vault");
    write_receipt(
        &receipt,
        &[mutation(
            "managed-binary",
            &vault,
            "claustrum",
            "0.15.0",
            &sha,
        )],
    );
    let handle = SupervisorHandle::new();
    let supervisor = Supervisor::new_for_test(Arc::default(), RestartPolicy::default())
        .with_handle(handle.clone());
    let args = [
        "hide-sleep".into(),
        go.display().to_string(),
        log.display().to_string(),
    ];
    let module = supervised(&supervisor, vault, "claustrum", true, args.into());
    running(&module).await;
    fs::write(&go, "").unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !log.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the program must hide its file");

    let process = module.version_process().unwrap();
    assert!(crate::supervise::hides_image(process.pid, process.start));
    let seen = Observer::new(receipt).sample(&handle);
    let (_, release) = seen.rows["claustrum"].running.as_ref().unwrap();
    assert_eq!(release.version, "0.15.0");
    module.stop().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn supervisor_list_versions_use_only_verified_cached_observations() {
    let root = ScratchDir::new("supervisor-versions");
    let root: &Path = &root;
    let receipt = root.join("installer-manifest.json");
    let aft = root.join("aft");
    let bus = root.join("ckbus");
    let gateway = root.join("subc-mcp");
    let custom = root.join("manual-build");
    let aft_sha = place_program(&aft, "aft");
    let bus_sha = place_program(&bus, "bus");
    let gateway_sha = place_program(&gateway, "first gateway");
    let custom_sha = place_program(&custom, "packaged");
    place_program(&custom, "hand-built");
    let mut entries = vec![
        mutation("managed-binary", &aft, "aft", "0.86.0", &aft_sha),
        mutation("binary-placement", &bus, "core", "0.13.121", &bus_sha),
        mutation("managed-binary", &gateway, "core", "0.2.74", &gateway_sha),
        mutation("managed-binary", &custom, "custom", "1.0.0", &custom_sha),
    ];
    let registry = Arc::new(Registry::default());
    let handle = SupervisorHandle::new();
    let supervisor = Supervisor::new_for_test(registry.clone(), RestartPolicy::default())
        .with_handle(handle.clone());
    let running_aft = module(&supervisor, aft.clone(), "aft", true);
    let running_gateway = module(&supervisor, gateway.clone(), "subc-mcp", true);
    let _stopped_bus = module(&supervisor, bus.clone(), "ckbus", false);
    let _manual = module(&supervisor, custom, "manual-build", false);
    let _without_row = module(
        &supervisor,
        root.join("no-receipt-row"),
        "no-receipt-row",
        false,
    );
    running(&running_aft).await;
    running(&running_gateway).await;
    let manifest =
        subc_protocol::manifest::ModuleManifest::builder("manual-build", "9.9.9").build();
    registry
        .register_with_control_ops(
            manifest,
            subc_protocol::PROTOCOL_VERSION,
            ConnectionId::new(9),
            Vec::new(),
        )
        .unwrap();

    let mut observer = Observer::new(receipt.clone());
    let (publish, view) = View::channel(observer.sample(&handle));
    let mut handler = ControlHandler::new(registry)
        .with_supervisor(handle.clone())
        .with_daemon_provenance(std::process::id(), 1_793_600_000_000, None, None, None);
    handler.module_versions = Some(view);
    let before = list(&handler).await;
    no_version(row(&before, "aft"));
    assert!(before["daemon"].get("release").is_none());

    write_receipt(&receipt, &entries);
    let first = Arc::new(observer.sample(&handle));
    publish
        .send(first)
        .unwrap_or_else(|_| panic!("lost cache reader"));
    handler.release = Some("0.25.79".into());
    let first = list(&handler).await;
    assert_eq!(row(&first, "subc-mcp")["version"], "0.2.74");
    assert!(row(&first, "subc-mcp").get("installed_version").is_none());

    let next_sha = place_program(&gateway, "second gateway");
    entries[2] = mutation("managed-binary", &gateway, "core", "0.2.75", &next_sha);
    write_receipt(&receipt, &entries);
    publish
        .send(Arc::new(observer.sample(&handle)))
        .unwrap_or_else(|_| panic!("lost cache reader"));
    let measured = observer.reads;
    assert_eq!(measured.receipt_reads, 2);
    assert_eq!(measured.digest_attempts, 5);
    observer.sample(&handle);
    assert_eq!(observer.reads.receipt_reads, measured.receipt_reads);
    assert_eq!(observer.reads.digest_attempts, measured.digest_attempts);
    let measured = observer.reads;
    // Hide the receipt and replace the bus binary without publishing a new
    // sample. A synchronous read would see different inputs from the cache.
    let hidden_receipt = receipt.with_extension("hidden");
    let hidden_bus = bus.with_extension("hidden");
    fs::rename(&receipt, &hidden_receipt).unwrap();
    fs::rename(&bus, &hidden_bus).unwrap();
    place_program(&bus, "manually replaced after sample");

    let example: Value = serde_json::from_slice(include_bytes!(
        "../../../../vectors/supervisor-reads-v1/versions.json"
    ))
    .unwrap();

    for _ in 0..3 {
        let reply = list(&handler).await;
        let aft = row(&reply, "aft");
        assert_eq!(aft["version"], "0.86.0");
        assert!(aft.get("comes_with").is_none());
        let bus = row(&reply, "ckbus");
        assert_eq!(bus["version"], "0.13.121");
        assert_eq!(bus["comes_with"], "core");
        assert!(bus.get("installed_version").is_none());
        let gateway = row(&reply, "subc-mcp");
        assert_eq!(gateway["version"], "0.2.74");
        assert_eq!(gateway["installed_version"], "0.2.75");
        assert_eq!(gateway["pending_reload"]["image"]["status"], "mismatch");
        no_version(row(&reply, "manual-build"));
        no_version(row(&reply, "no-receipt-row"));
        assert_eq!(reply["daemon"]["release"], "0.25.79");
        assert_eq!(reply["daemon"]["version"], crate::VERSION);
        for expected in example["body"]["modules"].as_array().unwrap() {
            let actual = row(&reply, expected["module_id"].as_str().unwrap());
            for (key, value) in expected.as_object().unwrap() {
                assert_eq!(&actual[key], value, "{key} in {actual}");
            }
        }
    }
    assert_eq!(observer.reads, measured);
    fs::rename(hidden_receipt, &receipt).unwrap();
    fs::rename(hidden_bus, bus).unwrap();

    // A daemon that did not start either process can recover a match but must
    // not use a newer disk image as evidence for the old running process.
    assert_eq!(place_program(&root.join("aft"), "aft"), aft_sha);
    let mut resumed = Observer::new(receipt.clone());
    publish
        .send(Arc::new(resumed.sample(&handle)))
        .unwrap_or_else(|_| panic!("lost cache reader"));
    let reply = list(&handler).await;
    assert_eq!(row(&reply, "aft")["version"], "0.86.0");
    no_version(row(&reply, "subc-mcp"));

    running_gateway.set_enabled(false).await.unwrap();
    running_gateway.set_enabled(true).await.unwrap();
    running(&running_gateway).await;
    no_version(row(&list(&handler).await, "subc-mcp"));
    publish
        .send(Arc::new(observer.sample(&handle)))
        .unwrap_or_else(|_| panic!("lost cache reader"));
    let reply = list(&handler).await;
    let gateway = row(&reply, "subc-mcp");
    assert_eq!(gateway["version"], "0.2.75");
    assert!(gateway.get("installed_version").is_none());

    running_aft.stop().await.unwrap();
    running_gateway.stop().await.unwrap();
}
