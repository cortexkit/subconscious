//! What a connection does once nobody wants it any more, against a server that takes
//! every sign-in and hangs up at once.

use crate::{
    bootstrap::plane::{NatsBroker, OpenClient, Reconnect},
    credentials::Credentials,
    federation::test_support::KeyVault,
};
use serde_json::json;
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::{broadcast, Notify},
};

/// Counts connections. The first one stays open until `hang_up`; the others end right
/// after their sign-in.
async fn server(hang_up: Arc<Notify>) -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("nats://{}", listener.local_addr().unwrap());
    let connections = Arc::new(AtomicUsize::new(0));
    let counted = connections.clone();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let first = counted.fetch_add(1, Ordering::SeqCst) == 0;
            let hang_up = hang_up.clone();
            tokio::spawn(async move {
                let info = json!({
                    "server_id": "S", "version": "2.10.0", "proto": 1, "headers": true,
                    "max_payload": 1024, "auth_required": true, "nonce": "nonce",
                });
                let (read, mut write) = stream.split();
                write
                    .write_all(format!("INFO {info}\r\n").as_bytes())
                    .await
                    .unwrap();
                let mut lines = BufReader::new(read).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if line == "PING" {
                        break;
                    }
                }
                let _ = write.write_all(b"PONG\r\n").await;
                if first {
                    hang_up.notified().await;
                }
            });
        }
    });
    (url, connections)
}

/// Opens a connection and lets the server hang up. Returns the client, its owner and the
/// number of connections that the server saw.
async fn hung_up() -> (OpenClient, Arc<AtomicUsize>) {
    let hang_up = Arc::new(Notify::new());
    let (url, connections) = server(hang_up.clone()).await;
    let credentials = Arc::new(Credentials::new(Arc::new(KeyVault::default())));
    let user = credentials.custody.generate_user();
    let open = NatsBroker::new(url, credentials)
        .connect(
            "jwt",
            &user,
            "test",
            Reconnect::WhileOwned,
            broadcast::channel(1).0,
        )
        .await
        .unwrap();
    assert_eq!(connections.load(Ordering::SeqCst), 1);
    hang_up.notify_one();
    (open, connections)
}

#[tokio::test]
async fn an_owned_connection_keeps_trying() {
    let (_open, connections) = hung_up().await;
    tokio::time::timeout(Duration::from_secs(20), async {
        while connections.load(Ordering::SeqCst) < 4 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the client tries again and again");
}

#[tokio::test]
async fn an_abandoned_connection_never_tries_again() {
    let (open, connections) = hung_up().await;
    // Somebody may still hold a copy of the client, as a request in progress does.
    let OpenClient {
        client: _client,
        owner,
        ..
    } = open;
    drop(owner);
    // An owned connection is back four times within this time.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(connections.load(Ordering::SeqCst), 1);
}
