/// The bytes of a sample set recorded before replies carried
/// `catalog_complete`. Those sets are published and keep their bytes, so check
/// the member and leave it out.
fn catalog_vector_bytes(body: &[u8]) -> Vec<u8> {
    split_catalog_complete(body).0
}

/// The bytes of a sample with `catalog_complete`.
#[cfg(unix)]
fn catalog_complete_vector_bytes(body: &[u8]) -> Vec<u8> {
    let (mut bytes, member) = split_catalog_complete(body);
    assert_eq!(bytes.split_off(bytes.len() - 2), b"}\n");
    [bytes.as_slice(), member, b"}\n"].concat()
}

fn split_catalog_complete(body: &[u8]) -> (Vec<u8>, &'static [u8]) {
    let (rest, member) = [
        b",\"catalog_complete\":true".as_slice(),
        b",\"catalog_complete\":false",
    ]
    .into_iter()
    .find_map(|member| Some((body.strip_suffix(b"}")?.strip_suffix(member)?, member)))
    .expect("every reply ends with catalog_complete");
    (linux_catalog_bytes(&[rest, b"}"].concat()), member)
}

fn linux_catalog_bytes(body: &[u8]) -> Vec<u8> {
    let mut bytes = if cfg!(target_os = "linux") {
        body.to_vec()
    } else if cfg!(target_os = "macos") {
        // The shared pin records Linux bytes. Only macOS serves the permission
        // guide, after every other op, so verify and remove just that tail.
        let tail: String = super::advertised_ops::SETUP_OPS
            .iter()
            .map(|op| format!(",\"{op}\""))
            .collect::<String>()
            + "]}";
        let body = std::str::from_utf8(body).unwrap();
        let common = body.strip_suffix(&tail).expect("permission guide ops");
        [common.as_bytes(), b"]}"].concat()
    } else {
        // The shared pin records Linux bytes. Verify the native reply omits
        // both staged ops, then restore just that platform difference.
        const BASE: &str = r#""daemon.upgrade_in_place","activity.record""#;
        const SUPPORTED: &str =
            r#""daemon.upgrade_in_place","daemon.prepare_upgrade","daemon.commit_upgrade","activity.record""#;
        let body = std::str::from_utf8(body).unwrap();
        assert!(!body.contains(r#""daemon.prepare_upgrade""#));
        assert!(!body.contains(r#""daemon.commit_upgrade""#));
        assert_eq!(body.matches(BASE).count(), 1);
        body.replacen(BASE, SUPPORTED, 1).into_bytes()
    };
    bytes.push(b'\n');
    bytes
}

#[tokio::test]
async fn catalog_icon_v1_vectors() {
    use sha2::{Digest, Sha256};
    use std::{fs, path::Path};

    let registry = Arc::new(Registry::default());
    let supervisor_handle = SupervisorHandle::new();
    // Catalog entries include the daemon incarnation even for unsupervised modules.
    let _supervisor = Supervisor::new_for_test(Arc::clone(&registry), RestartPolicy::default())
        .with_handle(supervisor_handle.clone())
        .with_daemon_incarnation("catalog-icon-fixture".to_owned());
    let handler = ControlHandler::new(registry).with_supervisor(supervisor_handle);

    for (connection, module_id, display_name, icon) in [
        (1, "sample-notes", "Sample Notes", Some("file-text")),
        (2, "sample-plain", "Sample Plain", None),
    ] {
        let manifest = ModuleManifest::builder(module_id, "0.1.0")
            .protocol_ver(PROTOCOL_VERSION)
            .display_name(Some(display_name.to_owned()))
            .unwrap();
        let manifest = match icon {
            Some(icon) => manifest.icon(icon).unwrap(),
            None => manifest,
        }
        .build();
        let hello = ModuleHelloBody {
            module_capabilities: None,
            resume_token: None,
            manifest,
            protocol_ver: PROTOCOL_VERSION,
            control_ops: None,
            launch_nonce: None,
        };
        let frame = Frame::build(
            FrameType::Hello,
            control_flags(),
            0,
            0,
            1,
            serde_json::to_vec(&hello).unwrap(),
        )
        .unwrap();
        let ack = handler
            .handle_control(ConnectionId::new(connection), frame)
            .unwrap();
        assert_eq!(ack[0].header.ty, FrameType::HelloAck, "{module_id}");
    }

    let request = br#"{"op":"catalog.list"}"#;
    let frame = Frame::build(FrameType::Request, control_flags(), 0, 0, 1, request.to_vec()).unwrap();
    let (ctx, _rx) = route_ctx(ConnectionId::new(3));
    let replies = handler.handle_control_frame(&ctx, frame).await.unwrap();
    let [reply] = replies.as_slice() else {
        panic!("expected one catalog.list reply");
    };
    assert_eq!(reply.header.ty, FrameType::Response);
    let body: Value = serde_json::from_slice(&reply.body).unwrap();
    let modules = body["modules"].as_array().unwrap();
    assert_eq!(modules.len(), 2);
    let entry = |id: &str| modules.iter().find(|module| module["module_id"] == id).unwrap();
    let notes = entry("sample-notes");
    assert_eq!(notes["display_name"], "Sample Notes");
    assert_eq!(notes["icon"], "file-text");
    let plain = entry("sample-plain");
    assert_eq!(plain["display_name"], "Sample Plain");
    assert!(plain.get("icon").is_none(), "icon must be omitted, not null");

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/catalog-icon-v1");
    let update = std::env::var_os("UPDATE_CATALOG_ICON_VECTORS").is_some();
    let check_sample = |name: &str, bytes: &[u8]| {
        let path = root.join(name);
        if update {
            fs::write(&path, bytes).unwrap();
        } else {
            assert_eq!(fs::read(&path).unwrap(), bytes, "{}", path.display());
        }
    };
    let mut sums = String::new();
    for (name, bytes) in [
        ("catalog-list-request.json", [request.as_slice(), b"\n"].concat()),
        ("catalog-list.reply.json", catalog_vector_bytes(&reply.body)),
    ] {
        check_sample(name, &bytes);
        use std::fmt::Write as _;
        writeln!(sums, "{:x}  {name}", Sha256::digest(&bytes)).unwrap();
    }
    check_sample("SHA256SUMS", sums.as_bytes());
}
