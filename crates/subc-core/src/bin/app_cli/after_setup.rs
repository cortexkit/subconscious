//! `ck app open alfonso-desktop --after-setup`: Continue in the small Alfonso.

use super::*;
#[cfg(not(target_os = "macos"))]
use subc_control::AppTrustedReply as TrustedReply;
use subc_core::setup::{continue_after_setup, first_app};

pub(super) async fn run(
    pair: String,
    bundled: bool,
    connection: Option<&Path>,
    output: JsonOutput,
) -> Result<(), CkError> {
    let result = if bundled {
        let mut args: Vec<OsString> = Vec::new();
        if let Some(connection) = connection {
            args.extend(["--subc".into(), connection.into()]);
        }
        args.extend(["app", "open", ALFONSO, AFTER_SETUP, &pair].map(OsString::from));
        if output.enabled {
            args.push("--json".into());
        }
        match continue_after_setup(&pair, args, env!("CARGO_BIN_NAME") == "ck-under-test") {
            // The installed `ck` has already answered on this output.
            Ok(0) => return Ok(()),
            Ok(exit_code) => return Err(CkError::RenderedExit { exit_code }),
            Err(refusal) => Err(refusal),
        }
    } else {
        open(pair, connection.map(Path::to_owned)).await?
    };
    if output.enabled {
        print_json(&first_app::answer(&result))?;
    } else {
        match &result {
            Ok(()) => println!("Alfonso is open."),
            Err(refusal) => println!("{}", refusal.sentence()),
        }
    }
    result.map_err(|_| CkError::RenderedExit { exit_code: 1 })
}

/// How long to ask the service whether the app runs. It is asked twice, and
/// the small Alfonso waits 90 seconds for the whole command: 10 for the lock,
/// 40 for the checks, 30 for the opening and this.
#[cfg(not(target_os = "macos"))]
const RUNNING_LIMIT: Duration = Duration::from_secs(3);

/// The checks block, so they run beside the async runtime.
async fn open(
    pair: String,
    connection: Option<PathBuf>,
) -> Result<Result<(), first_app::Refusal>, CkError> {
    #[cfg(not(target_os = "macos"))]
    let service = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        #[cfg(target_os = "macos")]
        let mut app = {
            let _ = connection;
            match first_app::MacApp::installed() {
                Ok(app) => app,
                Err(error) => {
                    eprintln!("ck app open: {error}");
                    return Ok(Err(first_app::Refusal::NotThisInstall));
                }
            }
        };
        #[cfg(not(target_os = "macos"))]
        let mut app = ServiceApp {
            service,
            connection,
        };
        Ok(first_app::open_after_setup(
            &pair,
            &mut app,
            &first_app::Limits::default(),
        ))
    })
    .await
    .map_err(|error| CkError::Message(format!("the app check stopped: {error}")))?
}

/// How long the opening itself may take. No version waits after a first install.
#[cfg(not(target_os = "macos"))]
const OPEN_LIMIT: Duration = Duration::from_secs(30);

/// Open the installed app: the system does it on macOS, the service elsewhere,
/// because only an app that the service started is recognised by it.
pub(super) fn open_app(
    service: tokio::runtime::Handle,
    connection: Option<PathBuf>,
) -> Result<(), String> {
    use first_app::App as _;
    #[cfg(target_os = "macos")]
    {
        let _ = (service, connection);
        first_app::MacApp::installed()?.open()
    }
    #[cfg(not(target_os = "macos"))]
    ServiceApp {
        service,
        connection,
    }
    .open()
}

/// On Windows and Linux only the service opens the app, and it checks the
/// program again when it does.
#[cfg(not(target_os = "macos"))]
struct ServiceApp {
    service: tokio::runtime::Handle,
    connection: Option<PathBuf>,
}

#[cfg(not(target_os = "macos"))]
impl ServiceApp {
    async fn connect(connection: Option<PathBuf>) -> Result<CkClient, CkError> {
        let resolved = discover_connection_file(connection.as_deref())?;
        CkClient::connect_owner_local(resolved, "app").await
    }
}

#[cfg(not(target_os = "macos"))]
impl first_app::App for ServiceApp {
    fn running(&mut self) -> first_app::Running {
        let connection = self.connection.clone();
        let check = self.service.block_on(async {
            // An unreachable service has no running app; opening reports it.
            time::timeout(RUNNING_LIMIT, async {
                let mut client = Self::connect(connection).await.ok()?;
                let reply = client
                    .rpc_value_with_timeout(
                        AppTrustedRequest::new().with_launch_check(),
                        RUNNING_LIMIT,
                    )
                    .await
                    .ok()?;
                let reply: TrustedReply<AppBuildEntry> = serde_json::from_value(reply).ok()?;
                reply.launch_check
            })
            .await
            .ok()
            .flatten()
        });
        if check.is_some_and(|check| check.reason == "already_running") {
            first_app::Running::Installed
        } else {
            first_app::Running::No
        }
    }

    fn open(&mut self) -> Result<(), String> {
        let connection = self.connection.clone();
        let reply = self.service.block_on(async {
            time::timeout(OPEN_LIMIT, async {
                let mut client = Self::connect(connection).await?;
                request_open(&mut client, &AppOpenRequest::new(ALFONSO), OPEN_LIMIT).await
            })
            .await
            .map_err(|_| CkError::Message("the service did not answer in time".into()))?
        });
        let reply = reply.map_err(|error| error.to_string())?;
        write_open_reply(reply, false, &mut io::sink()).map_err(|error| error.to_string())
    }
}
