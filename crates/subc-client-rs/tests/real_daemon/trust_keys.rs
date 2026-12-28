use super::*;
use std::io::{Read, Write};
use subc_client_rs::{TrustKeysError, TrustKeysRefresh, TrustKeysResult, TrustKeysSource};

/// The list a daemon built for tests starts with.
const BUILT_IN: &str = include_str!("../../../subc-daemon/src/release_trust/test-bundle.json");

/// Answer every request with "not modified", the server's reply when the
/// stored list is already the newest, and record the request. The answer takes
/// a moment, so that refreshes that start together overlap.
fn unchanged_list_server() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            // The request can come in pieces. Closing with unread bytes resets the
            // connection, and the daemon loses the answer.
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut piece = [0; 4096];
                let read = stream.read(&mut piece).unwrap();
                assert_ne!(read, 0, "the request ends early");
                request.extend_from_slice(&piece[..read]);
            }
            let request = String::from_utf8_lossy(&request);
            let line = request.lines().next().unwrap_or_default();
            seen.lock().unwrap().push(line.to_owned());
            std::thread::sleep(Duration::from_millis(500));
            stream
                .write_all(b"HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n")
                .unwrap();
        }
    });
    (url, requests)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn trust_keys_get_returns_the_real_daemons_list_with_and_without_a_refresh() {
    let daemon_bin = ensure_binary(
        &workspace_root(),
        &[
            "build",
            "--locked",
            "-p",
            "subc-core",
            "--bin",
            "ck-subc",
            "--features",
            "test-support",
            "--message-format=json",
        ],
    );
    let temp_dir = unique_temp_dir("subc-client-rs-trust-keys");
    let runtime_dir = temp_dir.join("runtime");
    let config_dir = temp_dir.join("config");
    let data_dir = temp_dir.join("data");
    fs::create_dir_all(&runtime_dir).unwrap();
    write_empty_config(&config_dir);
    let (url, requests) = unchanged_list_server();
    let child =
        cortexkit_test_support::dev_command(cortexkit_test_support::ckdev_binary(&daemon_bin))
            .env_remove(subc_protocol::SUBC_MODULE_ID_ENV)
            .env_remove(subc_protocol::SUBC_LAUNCH_NONCE_ENV)
            .env_remove(subc_client_rs::launch_nonce::LAUNCH_NONCE_FD_ENV)
            .env("XDG_RUNTIME_DIR", &runtime_dir)
            .env("XDG_CONFIG_HOME", &config_dir)
            .env("XDG_DATA_HOME", &data_dir)
            // On Windows the key list lives here instead of in XDG_DATA_HOME.
            .env("LOCALAPPDATA", &data_dir)
            .env("CK_TEST_KEY_LIST_BASE_URL", &url)
            // The check for updates comes before the key list. Nothing answers here.
            .env("CK_RELEASE_INDEX_URL", "http://127.0.0.1:9/index.json")
            .env("SUBC_PORT", "0")
            .env("SUBC_CGROUP_PLACEMENT", "disabled")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
    let mut daemon = LiveDaemon {
        child,
        connection_file: runtime_dir.join("subc-connection.json"),
        runtime_dir,
        config_dir,
    };
    wait_for_connection_file(&daemon.connection_file, START_TIMEOUT).await;
    let manifest = inline_module_manifest("trust-keys-reader", &["tool"]);
    let (handle, serving) = spawn_inline_module(&daemon.connection_file, manifest).await;
    assert!(handle.daemon_ops().iter().any(|op| op == "trust.keys_get"));

    // The daemon asks for a newer list by itself after its first check for updates,
    // and gives that check up to two minutes.
    let asked = ["GET /.well-known/cortexkit-keys.json HTTP/1.1"];
    tokio::time::timeout(Duration::from_secs(150), async {
        while requests.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the daemon asks for the list");

    let list = BUILT_IN.trim_end_matches('\n');
    let stored = handle.trust_keys_get(false).await.unwrap();
    let source = TrustKeysSource::Local;
    assert_eq!(stored.result, TrustKeysResult::Local { source });
    assert_eq!(stored.envelope.as_deref(), Some(list));
    assert_eq!(*requests.lock().unwrap(), asked, "a plain read is local");

    // A program that isn't a module gets the same list, but no refresh.
    let consumer = SubcConsumer::connect(&daemon.connection_file, fast_consumer_options())
        .await
        .unwrap();
    assert_eq!(consumer.trust_keys_get(false).await.unwrap(), stored);
    let refused = consumer.trust_keys_get(true).await.unwrap_err();
    assert!(matches!(refused, TrustKeysError::Refused(_)));
    assert_eq!(refused.code(), Some("operator_carrier_required"));
    assert_eq!(*requests.lock().unwrap(), asked);
    consumer.close().await;

    // Those that start while the daemon's own request runs share its answer. The
    // later ones come within a minute of it and must not cause another one.
    let calls: Vec<_> = (0..10)
        .map(|_| {
            let handle = handle.clone();
            tokio::spawn(async move { handle.trust_keys_get(true).await })
        })
        .collect();
    for call in calls {
        let refreshed = call.await.unwrap().unwrap();
        let refresh = TrustKeysRefresh::Unchanged;
        assert_eq!(refreshed.result, TrustKeysResult::Refreshed { refresh });
        assert_eq!(refreshed.envelope.as_deref(), Some(list));
    }
    assert_eq!(*requests.lock().unwrap(), asked);

    serving.abort();
    daemon.kill_and_wait();
}
