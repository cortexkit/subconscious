use std::{fs, path::Path};

use subc_control::{disk::DiskStatus, ops, ClientControlResponse};
use subc_protocol::PROTOCOL_VERSION;

#[test]
fn server_describe_disk_vectors_match_serializer_bytes() {
    const GIB: u64 = 1 << 30;
    let directory =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/server-describe-disk-v1");
    // A synthetic machine id in the daemon's format: 32 lowercase hex characters.
    const MACHINE_ID: &str = "4f1a9c2e7b3d40c88e2b6a1d5c9f3e70";
    for (name, sample, machine_id) in [
        ("healthy.json", Some((42 * GIB, false)), None),
        ("legacy.json", None, None),
        ("low.json", Some((3 * GIB / 2, true)), None),
        ("machine-id.json", Some((42 * GIB, false)), Some(MACHINE_ID)),
    ] {
        let response = ClientControlResponse::ServerDescribe {
            protocol_ver: PROTOCOL_VERSION,
            subc_ops: vec![ops::SERVER_DESCRIBE.into(), ops::CATALOG_LIST.into()],
            capabilities: vec!["manifest_registration_v1".into()],
            connected_clients: 1,
            counters: None,
            build_git_sha: None,
            build_lock_digest: None,
            capability_requirements: Vec::new(),
            machine_id: machine_id.map(str::to_owned),
            config_path: None,
            pid: Some(4242),
            uptime_ms: Some(90_123),
            disk: sample.map(|(available_bytes, low)| {
                Box::new(DiskStatus {
                    path: "/example/cortexkit/data".into(),
                    available_bytes,
                    total_bytes: 100 * GIB,
                    low,
                    checked_at_ms: 1_800_000_000_000,
                })
            }),
            operator_prompt: None,
        };
        let bytes = serde_json::to_vec(&response).unwrap();
        let path = directory.join(name);
        if std::env::var_os("UPDATE_GOLDEN").is_some() {
            fs::write(&path, &bytes).unwrap();
        }
        let committed = fs::read(path).unwrap();
        assert_eq!(committed, bytes, "{name}; regenerate with UPDATE_GOLDEN=1");
        assert_eq!(
            serde_json::from_slice::<ClientControlResponse>(&committed).unwrap(),
            response
        );
    }
}
