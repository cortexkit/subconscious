//! Ask logind for time to end supervised parts before Linux stops the user session.

mod bus_socket;

use std::{os::fd::OwnedFd, path::Path, time::Duration};

use futures_lite::StreamExt;
use tokio::time::{sleep, timeout};
use zbus::{
    proxy::{OwnerChangedStream, SignalStream},
    Connection, Proxy,
};

const SERVICE: &str = "org.freedesktop.login1";
const MANAGER_PATH: &str = "/org/freedesktop/login1";
const MANAGER_INTERFACE: &str = "org.freedesktop.login1.Manager";
const CONNECT_BUDGET: Duration = Duration::from_secs(5);
const RETRY_DELAY: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, Default)]
pub(crate) struct Bus {
    #[cfg(all(test, feature = "test-support"))]
    test_socket: Option<std::path::PathBuf>,
}

impl Bus {
    #[cfg(all(test, feature = "test-support"))]
    pub(crate) fn for_test(socket: std::path::PathBuf) -> Self {
        Self {
            test_socket: Some(socket),
        }
    }

    /// Return the inhibitor with the first shutdown request so the caller can
    /// keep it open after the bus monitor ends, until every part has stopped.
    pub(crate) async fn wait(self) -> OwnedFd {
        // Library tests must never take an inhibitor on the host's bus.
        #[cfg(test)]
        {
            #[cfg(feature = "test-support")]
            let socket = self.test_socket.as_deref();
            #[cfg(not(feature = "test-support"))]
            let socket: Option<&Path> = None;
            let Some(socket) = socket else {
                return std::future::pending().await;
            };
            watch(&[socket]).await
        }
        #[cfg(not(test))]
        // Only the system bus; never trust an address from the environment.
        watch(&[
            Path::new("/run/dbus/system_bus_socket"),
            Path::new("/var/run/dbus/system_bus_socket"),
        ])
        .await
    }
}

async fn arm(
    paths: &[&Path],
) -> zbus::Result<(SignalStream<'static>, OwnerChangedStream<'static>, OwnedFd)> {
    let mut connection = Err(zbus::Error::Failure("no system bus socket".into()));
    for path in paths {
        connection = bus_socket::connect(path).await;
        if connection.is_ok() {
            break;
        }
    }
    let connection: Connection = connection?;
    let logind = Proxy::new(&connection, SERVICE, MANAGER_PATH, MANAGER_INTERFACE).await?;
    // Install the match before taking the inhibitor: logind can signal as soon
    // as it grants the fd, even before our method reply reaches us.
    let signals = logind.receive_signal("PrepareForShutdown").await?;
    let owner = logind.receive_owner_changed().await?;
    let fd: zbus::zvariant::OwnedFd = logind
        .call(
            "Inhibit",
            &(
                "shutdown",
                "CortexKit",
                "CortexKit's parts end their work",
                "delay",
            ),
        )
        .await?;
    Ok((signals, owner, fd.into()))
}

async fn watch(paths: &[&Path]) -> OwnedFd {
    let mut unavailable = false;
    loop {
        let failure = match timeout(CONNECT_BUDGET, arm(paths)).await {
            Ok(Ok((mut signals, mut owner, inhibitor))) => {
                tracing::debug!("logind shutdown inhibitor acquired");
                unavailable = false;
                loop {
                    tokio::select! {
                        biased;
                        signal = signals.next() => {
                            let Some(signal) = signal else {
                                break "system bus disconnected".to_owned();
                            };
                            if matches!(signal.body().deserialize::<bool>(), Ok(true)) {
                                return inhibitor;
                            }
                        }
                        _ = owner.next() => break "logind or the system bus disconnected".to_owned(),
                    }
                }
            }
            Ok(Err(error)) => error.to_string(),
            Err(error) => error.to_string(),
        };
        if !unavailable {
            tracing::debug!(%failure, "logind shutdown inhibitor unavailable");
        }
        unavailable = true;
        sleep(RETRY_DELAY).await;
    }
}
