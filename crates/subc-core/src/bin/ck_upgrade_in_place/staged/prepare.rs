use std::{
    future::Future,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use subc_control::{
    upgrade_in_place::RELEASE_UPGRADE_CAPABILITY, ClientControlRequest, DaemonCommitUpgradeRequest,
    DaemonPrepareUpgradeReply, DaemonPrepareUpgradeRequest,
};
use subc_protocol::{ErrorBody, Flags, Frame, FrameType, Priority};
use subc_transport::{
    connection_file::{read_for_client, ConnectionInfo},
    read_frame, write_frame,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    time::{self, Instant},
};

use super::super::super::{
    authenticate_client, connection_choice::connect_tcp, AUTH_DEADLINE, CONNECT_TIMEOUT,
    CONTROL_RESPONSE_TIMEOUT,
};
use super::{serving::Installation, Options};

const PREPARE_WAIT: Duration = Duration::from_secs(300);
const GRANT_NS: u64 = 300_000_000_000;

#[derive(Debug, PartialEq, Eq)]
pub(in super::super::super) enum Failure {
    Refused {
        code: String,
        /// The service's `detail.reason`, for example which work made it busy.
        detail: Option<String>,
    },
    Unknown(&'static str),
}

impl Failure {
    fn refused(code: &str) -> Self {
        Self::Refused {
            code: code.into(),
            detail: None,
        }
    }
}

#[derive(Deserialize)]
pub(in super::super::super) struct StartupIdentity {
    pub pid: u32,
    pub executable: PathBuf,
    pub executable_sha256: String,
    pub core_version: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub build_git_sha: Option<String>,
}

pub(in super::super::super) struct PinnedClient {
    path: PathBuf,
    info: ConnectionInfo,
    pub stream: TcpStream,
    next_corr: u64,
}

pub(in super::super::super) struct Prepared {
    pub client: PinnedClient,
    pub identity: StartupIdentity,
    pub approval: DaemonPrepareUpgradeReply,
}

impl PinnedClient {
    pub async fn connect(path: PathBuf) -> Result<Self, Failure> {
        let info =
            read_for_client(&path).map_err(|_| Failure::refused("invalid_connection_file"))?;
        let endpoint = info
            .endpoints
            .first()
            .ok_or_else(|| Failure::refused("missing_first_endpoint"))?;
        let ip: IpAddr = endpoint
            .host
            .parse()
            .ok()
            .filter(IpAddr::is_loopback)
            .ok_or_else(|| Failure::refused("first_endpoint_not_loopback"))?;
        let mut stream = time::timeout(
            CONNECT_TIMEOUT,
            connect_tcp(SocketAddr::new(ip, endpoint.port)),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or_else(|| Failure::refused("named_daemon_unreachable"))?;
        authenticate_client(&mut stream, &info, AUTH_DEADLINE)
            .await
            .map_err(|_| Failure::refused("named_daemon_authentication_failed"))?;
        Ok(Self {
            path,
            info,
            stream,
            next_corr: 1,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn check_record(&self) -> Result<(), Failure> {
        if read_for_client(&self.path).is_ok_and(|current| current == self.info) {
            Ok(())
        } else {
            Err(Failure::refused("connection_file_changed"))
        }
    }

    pub fn request_frame(&mut self, request: &impl Serialize) -> Result<Frame, Failure> {
        let corr = self.next_corr;
        self.next_corr = corr
            .checked_add(1)
            .ok_or(Failure::Unknown("control_correlations_exhausted"))?;
        let body = serde_json::to_vec(request)
            .map_err(|_| Failure::Unknown("control_request_encoding_failed"))?;
        Frame::build(
            FrameType::Request,
            Flags::new(false, Priority::Interactive, false),
            0,
            0,
            corr,
            body,
        )
        .map_err(|_| Failure::Unknown("control_request_encoding_failed"))
    }
}

/// The clock approvals expire on, in nanoseconds. It must be the service's
/// clock, which keeps counting while the computer sleeps.
pub(super) fn approval_clock() -> Result<u64, &'static str> {
    u64::try_from(subc_uptime::suspend_inclusive_now().as_nanos())
        .map_err(|_| "monotonic_clock_unavailable")
}

/// `installation` receives the running service as soon as it is identified, so
/// the caller can still say what is running after a refusal. `parent_gone`
/// resolves when nobody is left to act on an approval; the connection then
/// closes, which withdraws the prompt.
pub(in super::super::super) async fn prepare(
    options: Options,
    installation: &mut Option<Installation>,
    parent_gone: impl Future<Output = &'static str>,
) -> Result<Prepared, Failure> {
    let mut client = PinnedClient::connect(options.path).await?;
    let describe = client.request_frame(&ClientControlRequest::ServerDescribe {})?;
    let reply = round_trip(&mut client.stream, &describe, CONTROL_RESPONSE_TIMEOUT).await?;
    let description = decode_description(&reply)?;
    let identity = startup_identity(&description, client.info.pid);
    *installation = identity.as_ref().map(|identity| {
        Installation::new(
            client.path.clone(),
            identity,
            options.request.executable_sha256(),
        )
    });
    check_capabilities(&description)?;
    // A service that doesn't know releases would ask the person instead.
    if options.request.is_release() && !takes_releases(&description) {
        return Err(Failure::refused("staged_upgrade_unsupported"));
    }
    let identity = identity.ok_or_else(|| Failure::refused("invalid_daemon_identity"))?;
    client.check_record()?;
    let frame = client.request_frame(&options.request)?;
    let approval = tokio::select! {
        biased;
        reason = parent_gone => return Err(Failure::Unknown(reason)),
        approval = request_approval(&mut client.stream, &frame, &options.request, || {
            approval_clock().map_err(Failure::Unknown)
        }) => approval?,
    };
    Ok(Prepared {
        client,
        identity,
        approval,
    })
}

/// Ask the service at `path` what it is, without changing anything.
pub(super) async fn describe(path: PathBuf) -> Result<(Value, Option<StartupIdentity>), Failure> {
    let mut client = PinnedClient::connect(path).await?;
    let describe = client.request_frame(&ClientControlRequest::ServerDescribe {})?;
    let reply = round_trip(&mut client.stream, &describe, CONTROL_RESPONSE_TIMEOUT).await?;
    let description = decode_description(&reply)?;
    let identity = startup_identity(&description, client.info.pid);
    Ok((description, identity))
}

pub(super) fn takes_releases(description: &Value) -> bool {
    check_capabilities(description).is_ok()
        && description["capabilities"].as_array().is_some_and(|names| {
            names
                .iter()
                .any(|name| name.as_str() == Some(RELEASE_UPGRADE_CAPABILITY))
        })
}

fn decode_description(reply: &Frame) -> Result<Value, Failure> {
    if reply.header.ty != FrameType::Response {
        return Err(Failure::refused("server_describe_refused"));
    }
    let description: Value = serde_json::from_slice(&reply.body)
        .map_err(|_| Failure::refused("invalid_server_description"))?;
    if description["op"] != "server.describe" {
        return Err(Failure::refused("invalid_server_description"));
    }
    Ok(description)
}

fn check_capabilities(description: &Value) -> Result<(), Failure> {
    let ops = description["subc_ops"].as_array();
    if !ops.is_some_and(|ops| {
        [
            DaemonPrepareUpgradeRequest::OP,
            DaemonCommitUpgradeRequest::OP,
        ]
        .iter()
        .all(|required| ops.iter().any(|op| op.as_str() == Some(required)))
    }) {
        return Err(Failure::refused("staged_upgrade_unsupported"));
    }
    Ok(())
}

fn startup_identity(description: &Value, record_pid: u32) -> Option<StartupIdentity> {
    let identity =
        StartupIdentity::deserialize(&description["counters"]["daemon_identity"]).ok()?;
    let valid = identity.pid != 0
        && identity.pid == record_pid
        && identity.executable.is_absolute()
        && !identity.core_version.trim().is_empty()
        && identity
            .build_git_sha
            .as_ref()
            .is_none_or(|sha| !sha.trim().is_empty())
        && DaemonPrepareUpgradeRequest::new(identity.executable_sha256.as_str()).is_ok();
    valid.then_some(identity)
}

async fn request_approval<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    frame: &Frame,
    request: &DaemonPrepareUpgradeRequest,
    mut clock: impl FnMut() -> Result<u64, Failure>,
) -> Result<DaemonPrepareUpgradeReply, Failure> {
    let send_ns = clock()?;
    let reply = round_trip_until(
        stream,
        frame,
        crate::ck_upgrade_in_place::staged_clock::deadline(PREPARE_WAIT),
    )
    .await?;
    validate_approval(&reply, frame.header.corr, request, send_ns, clock)
}

pub(super) async fn round_trip<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    request: &Frame,
    timeout: Duration,
) -> Result<Frame, Failure> {
    round_trip_until(stream, request, Instant::now() + timeout).await
}

async fn round_trip_until<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    request: &Frame,
    deadline: Instant,
) -> Result<Frame, Failure> {
    let expired = Failure::Unknown("control_request_timed_out");
    // Include the write in the budget. A timeout can leave a partial frame,
    // so the caller drops the connection instead of reusing its correlation.
    let result = time::timeout_at(deadline, async {
        write_frame(stream, request)
            .await
            .map_err(|_| Failure::Unknown("control_request_write_failed"))?;
        read_correlated(stream, request.header.corr, deadline).await
    })
    .await;
    if Instant::now() >= deadline {
        return Err(expired);
    }
    result.map_err(|_| expired)?
}

pub(super) async fn read_correlated<S: AsyncRead + Unpin>(
    stream: &mut S,
    corr: u64,
    deadline: Instant,
) -> Result<Frame, Failure> {
    loop {
        if Instant::now() >= deadline {
            return Err(Failure::Unknown("control_request_timed_out"));
        }
        let frame = read_frame(stream)
            .await
            .map_err(|_| Failure::Unknown("control_reply_read_failed"))?
            .ok_or(Failure::Unknown("control_connection_closed"))?;
        if frame.header.channel == 0 && frame.header.corr == corr {
            return Ok(frame);
        }
    }
}

pub(super) fn bounded_code(code: &str) -> bool {
    !code.is_empty()
        && code.len() <= 96
        && code
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// The bounded `detail.reason` of a service error, if it has one.
pub(super) fn detail_reason(error: &ErrorBody) -> Option<String> {
    error
        .detail
        .as_ref()?
        .get("reason")?
        .as_str()
        .filter(|reason| bounded_code(reason))
        .map(str::to_owned)
}

fn validate_approval(
    reply: &Frame,
    corr: u64,
    request: &DaemonPrepareUpgradeRequest,
    send_ns: u64,
    clock: impl FnOnce() -> Result<u64, Failure>,
) -> Result<DaemonPrepareUpgradeReply, Failure> {
    let malformed = || Failure::Unknown("invalid_prepare_reply");
    if reply.header.channel != 0 || reply.header.corr != corr {
        return Err(malformed());
    }
    match reply.header.ty {
        FrameType::Error => {
            if reply
                .body
                .iter()
                .copied()
                .find(|byte| !byte.is_ascii_whitespace())
                != Some(b'{')
            {
                return Err(malformed());
            }
            let error: ErrorBody = serde_json::from_slice(&reply.body).map_err(|_| malformed())?;
            // Report only a bounded error code, not the daemon's free-form body.
            if !bounded_code(&error.code) {
                return Err(malformed());
            }
            return Err(Failure::Refused {
                detail: detail_reason(&error),
                code: error.code,
            });
        }
        FrameType::Response => (),
        _ => return Err(malformed()),
    }
    let approval: DaemonPrepareUpgradeReply =
        serde_json::from_slice(&reply.body).map_err(|_| malformed())?;
    if approval.executable_sha256() != request.executable_sha256() {
        return Err(malformed());
    }
    let now = clock()?;
    let expires = approval.expires_at_monotonic_ns();
    let valid_decision = expires
        .checked_sub(GRANT_NS)
        .is_some_and(|decision| send_ns <= decision && decision <= now && now < expires);
    if !valid_decision {
        return Err(Failure::Unknown("invalid_prepare_lifetime"));
    }
    Ok(approval)
}

#[cfg(test)]
mod tests;
