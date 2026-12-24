//! A local HTTPS server whose certificate comes from an authority that no
//! built-in list knows, like that of a program that inspects connections.
//!
//! `ca.pem` and `ca.der` are the authority. It signed `server.der`, valid until
//! 2120, and `expired.der`, which ended in 2021. Both are for 127.0.0.1 and
//! localhost and use `server.key.der`. All were made with `openssl ca`, and the
//! authority's own key was not kept. They protect nothing.

use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    thread,
    time::Duration,
};

use rustls::{
    pki_types::{CertificateDer, PrivatePkcs8KeyDer},
    ServerConfig, ServerConnection, StreamOwned,
};

#[allow(dead_code, reason = "each user needs other certificates")]
pub const AUTHORITY: &[u8] = include_bytes!("ca.der");
#[allow(dead_code, reason = "each user needs other certificates")]
pub const AUTHORITY_FILE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/common/inspecting_program/ca.pem"
);
pub const VALID: &[u8] = include_bytes!("server.der");
#[allow(dead_code, reason = "each user needs other certificates")]
pub const EXPIRED: &[u8] = include_bytes!("expired.der");

pub struct Server {
    pub url: String,
    connections: Arc<AtomicUsize>,
}

impl Server {
    /// Gives every request `answer`, until the test process ends.
    pub fn start(certificate: &'static [u8], answer: &str) -> Self {
        let config = Arc::new(
            ServerConfig::builder_with_provider(Arc::new(
                rustls::crypto::aws_lc_rs::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(certificate)],
                PrivatePkcs8KeyDer::from(&include_bytes!("server.key.der")[..]).into(),
            )
            .unwrap(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("https://{}/health", listener.local_addr().unwrap());
        let connections = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&connections);
        let answer = answer.to_owned();
        thread::spawn(move || {
            for socket in listener.incoming().flatten() {
                counted.fetch_add(1, Ordering::SeqCst);
                let _ = socket.set_read_timeout(Some(Duration::from_secs(10)));
                let connection = ServerConnection::new(Arc::clone(&config)).unwrap();
                let mut stream = StreamOwned::new(connection, socket);
                // A client that refuses the certificate ends the connection here.
                if matches!(stream.read(&mut [0; 4096]), Ok(1..)) {
                    let _ = stream.write_all(answer.as_bytes());
                    stream.conn.send_close_notify();
                    let _ = stream.flush();
                }
            }
        });
        Self { url, connections }
    }

    #[allow(dead_code, reason = "each user needs other observations")]
    pub fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }
}
