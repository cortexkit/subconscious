//! A local proxy and a local server for tests of requests through a proxy.
//!
//! The proxy speaks HTTP and SOCKS5 on one port. It writes down what it was asked,
//! and leads every connection to one server, whatever name was asked for. The names
//! in the tests end in `.test`, which no name server knows, so a request that goes
//! around the proxy can't leave the computer.

#![allow(dead_code, reason = "each user needs other parts")]

use std::{
    io::{self, Read, Write},
    net::{Shutdown, SocketAddr, TcpListener, TcpStream},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

/// The variables that name a proxy or make an exception. A test removes them all
/// from its child before it sets its own.
pub const VARIABLES: [&str; 10] = [
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
    "CK_TEST_COMPUTER_PROXY",
    "CK_TEST_PROXY_SCRIPT",
];

pub const REFUSED: Proxy = Proxy::Say("HTTP/1.1 403 Forbidden\r\ncontent-length: 0\r\n\r\n");
pub const WANTS_SIGN_IN: Proxy = Proxy::Say(
    "HTTP/1.1 407 Proxy Authentication Required\r\nproxy-authenticate: Basic realm=\"x\"\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
);
pub const WANTS_WINDOWS_SIGN_IN: Proxy = Proxy::Say(
    "HTTP/1.1 407 Proxy Authentication Required\r\nproxy-authenticate: Negotiate\r\nproxy-authenticate: NTLM\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
);
pub const NONSENSE: Proxy = Proxy::Say("220 mail.example ready\r\n\r\n");

#[derive(Clone, Copy)]
pub enum Proxy {
    LeadTo(SocketAddr),
    Say(&'static str),
    /// Takes connections and never says a word.
    Silent,
}

pub struct StandInProxy {
    /// `127.0.0.1:port`
    pub place: String,
    seen: Arc<Mutex<Vec<String>>>,
}

impl StandInProxy {
    pub fn start(proxy: Proxy) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let place = listener.local_addr().unwrap().to_string();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let noted = Arc::clone(&seen);
        thread::spawn(move || {
            for client in listener.incoming().flatten() {
                let noted = Arc::clone(&noted);
                thread::spawn(move || {
                    let _ = client.set_read_timeout(Some(Duration::from_secs(20)));
                    let _ = serve(client, proxy, &noted);
                });
            }
        });
        Self { place, seen }
    }

    /// What clients asked for: the head of an HTTP request, or `SOCKS5 name:port`.
    pub fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

/// An address at which nothing listens. The port stays taken until the tests end, so
/// that no other test's server gets it.
pub fn nobody() -> String {
    use socket2::{Domain, Socket, Type};

    let socket = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
    let any_port = SocketAddr::from(([127, 0, 0, 1], 0));
    socket.bind(&any_port.into()).unwrap();
    let place = socket.local_addr().unwrap().as_socket().unwrap();
    std::mem::forget(socket);
    place.to_string()
}

fn serve(mut client: TcpStream, proxy: Proxy, seen: &Mutex<Vec<String>>) -> io::Result<()> {
    let mut first = [0];
    client.read_exact(&mut first)?;
    if let Proxy::Silent = proxy {
        thread::sleep(Duration::from_secs(60));
        return Ok(());
    }
    if first[0] == 5 {
        return socks(client, proxy, seen);
    }
    let head = head(&mut client, first[0])?;
    seen.lock().unwrap().push(head.clone());
    let server = match proxy {
        Proxy::Say(answer) => {
            client.write_all(answer.as_bytes())?;
            return client.shutdown(Shutdown::Write);
        }
        Proxy::LeadTo(server) => server,
        Proxy::Silent => return Ok(()),
    };
    let mut server = TcpStream::connect(server)?;
    if head.starts_with("CONNECT ") {
        client.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")?;
    } else {
        // A request without a tunnel has the whole address in its first line.
        let (line, rest) = head.split_once("\r\n").unwrap();
        let mut words = line.split(' ');
        let (method, url) = (words.next().unwrap(), words.next().unwrap());
        let path = url.splitn(4, '/').nth(3).unwrap_or_default();
        // In one piece, because simple test servers read a request only once.
        server.write_all(format!("{method} /{path} HTTP/1.1\r\n{rest}").as_bytes())?;
    }
    splice(client, server)
}

fn head(client: &mut TcpStream, first: u8) -> io::Result<String> {
    let mut head = vec![first];
    let mut byte = [0];
    while !head.ends_with(b"\r\n\r\n") {
        client.read_exact(&mut byte)?;
        head.push(byte[0]);
    }
    Ok(String::from_utf8(head).unwrap())
}

fn socks(mut client: TcpStream, proxy: Proxy, seen: &Mutex<Vec<String>>) -> io::Result<()> {
    let mut length = [0];
    client.read_exact(&mut length)?;
    client.read_exact(&mut vec![0; length[0].into()])?;
    client.write_all(&[5, 0])?;
    let mut question = [0; 4];
    client.read_exact(&mut question)?;
    let host = match question[3] {
        1 => {
            let mut ip = [0; 4];
            client.read_exact(&mut ip)?;
            std::net::Ipv4Addr::from(ip).to_string()
        }
        3 => {
            client.read_exact(&mut length)?;
            let mut name = vec![0; length[0].into()];
            client.read_exact(&mut name)?;
            String::from_utf8(name).unwrap()
        }
        other => panic!("SOCKS5 address of kind {other}"),
    };
    let mut port = [0; 2];
    client.read_exact(&mut port)?;
    let port = u16::from_be_bytes(port);
    seen.lock().unwrap().push(format!("SOCKS5 {host}:{port}"));
    let Proxy::LeadTo(server) = proxy else {
        // The rules of the proxy don't allow it.
        return client.write_all(&[5, 2, 0, 1, 0, 0, 0, 0, 0, 0]);
    };
    let server = TcpStream::connect(server)?;
    client.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0])?;
    splice(client, server)
}

fn splice(client: TcpStream, server: TcpStream) -> io::Result<()> {
    let (mut from_client, mut to_server) = (client.try_clone()?, server.try_clone()?);
    thread::spawn(move || {
        let _ = io::copy(&mut from_client, &mut to_server);
        let _ = to_server.shutdown(Shutdown::Write);
    });
    let (mut from_server, mut to_client) = (server, client);
    let _ = io::copy(&mut from_server, &mut to_client);
    to_client.shutdown(Shutdown::Write)
}

/// A server without encryption that gives every request the same answer.
pub struct PlainServer {
    pub address: SocketAddr,
    requests: Arc<AtomicUsize>,
}

impl PlainServer {
    pub fn start(answer: String) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&requests);
        thread::spawn(move || {
            for mut client in listener.incoming().flatten() {
                let _ = client.set_read_timeout(Some(Duration::from_secs(20)));
                let mut first = [0];
                if client.read_exact(&mut first).is_ok() && head(&mut client, first[0]).is_ok() {
                    counted.fetch_add(1, Ordering::SeqCst);
                    let _ = client.write_all(answer.as_bytes());
                    let _ = client.shutdown(Shutdown::Write);
                }
            }
        });
        Self { address, requests }
    }

    pub fn ok() -> Self {
        Self::start("HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok".into())
    }

    pub fn redirecting_to(url: &str) -> Self {
        Self::start(format!(
            "HTTP/1.1 302 Found\r\nlocation: {url}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
        ))
    }

    pub fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}
