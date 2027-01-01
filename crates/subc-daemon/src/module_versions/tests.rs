use std::{fs, io::Write as _};

use cortexkit_test_support::ScratchDir;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use subc_control::ModuleProtocol;
use subc_protocol::{Frame, FrameType};

use super::*;
use crate::{
    control::{control_flags, ControlHandler},
    registry::{ConnectionId, Registry},
    router::{FrameSink, RouteCtx},
    supervise::{RestartPolicy, SupervisedModule, Supervisor},
};

fn place_program(path: &Path, contents: &str) -> String {
    let staging = path.with_extension("next");
    fs::copy("/bin/sleep", &staging).unwrap();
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

fn module(supervisor: &Supervisor, root: &Path, id: &str, enabled: bool) -> SupervisedModule {
    supervisor
        .supervise_configured(
            ModuleSpec {
                module_id: id.into(),
                program: root.join(id),
                args: vec!["60".into()],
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

fn row<'a>(list: &'a Value, module_id: &str) -> &'a Value {
    list["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["module_id"] == module_id)
        .unwrap()
}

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
    let running_aft = module(&supervisor, root, "aft", true);
    let running_gateway = module(&supervisor, root, "subc-mcp", true);
    let _stopped_bus = module(&supervisor, root, "ckbus", false);
    let _manual = module(&supervisor, root, "manual-build", false);
    let _without_row = module(&supervisor, root, "no-receipt-row", false);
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
    let (publish, view) = watch::channel(Arc::new(observer.sample(&handle)));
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
