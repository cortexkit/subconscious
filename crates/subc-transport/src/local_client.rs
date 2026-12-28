//! Connect to the service's same-user local endpoint.

use std::io;

use tokio::io::{AsyncRead, AsyncWrite};

use crate::LocalEndpoint;

/// A connection to the local endpoint, whichever kind this system has.
pub trait LocalStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> LocalStream for T {}

/// Connect to `endpoint`. On Windows a second client can arrive before the
/// service has offered its next pipe instance; Windows then answers "busy",
/// which a Unix socket's queue never does. That is waited out for a moment, so
/// that a caller doesn't take a running service for an absent one.
pub async fn connect_local(endpoint: &LocalEndpoint) -> io::Result<Box<dyn LocalStream>> {
    match endpoint {
        #[cfg(unix)]
        LocalEndpoint::Unix { path } => Ok(Box::new(tokio::net::UnixStream::connect(path).await?)),
        #[cfg(windows)]
        LocalEndpoint::Pipe { name } => Ok(Box::new(connect_pipe(name).await?)),
        _ => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "unsupported local endpoint kind",
        )),
    }
}

#[cfg(windows)]
async fn connect_pipe(name: &str) -> io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    use std::time::Duration;
    use tokio::time::{sleep, Instant};

    const ERROR_PIPE_BUSY: i32 = 231;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match tokio::net::windows::named_pipe::ClientOptions::new().open(name) {
            Err(error)
                if error.raw_os_error() == Some(ERROR_PIPE_BUSY) && Instant::now() < deadline =>
            {
                sleep(Duration::from_millis(10)).await;
            }
            result => return result,
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use std::time::Duration;

    use tokio::net::windows::named_pipe::ServerOptions;

    use super::*;

    #[tokio::test]
    async fn a_client_waits_for_the_next_pipe_instance() {
        let name = format!(r"\\.\pipe\subc-transport-busy-{}", std::process::id());
        let endpoint = LocalEndpoint::Pipe { name: name.clone() };
        let first = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&name)
            .unwrap();
        let _one = connect_local(&endpoint).await.unwrap();
        first.connect().await.unwrap();

        let next = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let second = ServerOptions::new().create(&name).unwrap();
            second.connect().await.unwrap();
            second
        });
        let _two = connect_local(&endpoint).await.unwrap();
        next.await.unwrap();
    }

    #[tokio::test]
    async fn a_service_that_is_not_there_is_reported_at_once() {
        let endpoint = LocalEndpoint::Pipe {
            name: format!(r"\\.\pipe\subc-transport-absent-{}", std::process::id()),
        };
        let error = connect_local(&endpoint).await.err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }
}
