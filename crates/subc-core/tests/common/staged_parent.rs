//! Parent-side fixture for the private staged protocol. This driver is not an
//! installer: only the tests supply paths, candidate images and service PIDs.

use std::{
    fs::{self, File, Metadata, OpenOptions},
    future::{poll_fn, Future},
    io,
    net::{IpAddr, SocketAddr},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    task::Poll,
    time::Duration,
};

use rustix::fs::{flock, FlockOperation, OFlags};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use subc_protocol::{Flags, Frame, FrameType, Priority};
use subc_transport::{
    authenticate_client, read_for_client, read_frame, write_frame, ConnectionInfo,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
    process::{Child, ChildStdin, ChildStdout, Command},
    time::timeout,
};

type Result<T> = io::Result<T>;
const READ_ONLY_BUDGET: Duration = Duration::from_secs(10);

fn require(ok: bool, message: &'static str) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(io::Error::other(message))
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Stamp {
    inode: (u64, u64),
    mtime: (i64, i64),
    ctime: (i64, i64),
    size: u64,
}

impl Stamp {
    fn read(meta: Metadata) -> Result<Self> {
        require(meta.is_file(), "not a regular file")?;
        Ok(Self {
            inode: (meta.dev(), meta.ino()),
            mtime: (meta.mtime(), meta.mtime_nsec()),
            ctime: (meta.ctime(), meta.ctime_nsec()),
            size: meta.size(),
        })
    }

    fn at(path: &Path) -> Result<Self> {
        Self::read(fs::symlink_metadata(path)?)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Image {
    stamp: Stamp,
    pub digest: String,
}

impl Image {
    pub fn at(path: &Path) -> Result<Self> {
        let mut file = File::from(rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        )?);
        let stamp = Stamp::read(file.metadata()?)?;
        let mut sha = Sha256::new();
        io::copy(&mut file, &mut sha)?;
        require(
            stamp == Stamp::read(file.metadata()?)? && stamp == Stamp::at(path)?,
            "image changed while hashing",
        )?;
        Ok(Self {
            stamp,
            digest: format!("{:x}", sha.finalize()),
        })
    }
}

pub struct Installation {
    _lock: File,
    pub path: PathBuf,
}

impl Installation {
    /// Fixture writers, including any legacy placer, use this same lock file.
    /// Keep the guard through the terminal reply and any reconciliation.
    pub fn lock(path: PathBuf) -> Result<Self> {
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path.with_extension("placement.lock"))?;
        flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
        Ok(Self { _lock: lock, path })
    }

    pub async fn pin(&self, path: &Path, pid: u32) -> Result<Pinned<'_>> {
        let stamp = Stamp::at(path)?;
        let record = read_record(path)?;
        let original = Image::at(&self.path)?;
        let described = describe(&record).await?;
        let identity = &described["counters"]["daemon_identity"];
        require(
            record.pid == pid
                && described["pid"] == pid
                && identity["pid"] == pid
                && identity["executable"].as_str().map(Path::new) == Some(self.path.as_path())
                && identity["executable_sha256"] == original.digest
                && identity["core_version"]
                    .as_str()
                    .is_some_and(|version| !version.is_empty())
                && identity
                    .as_object()
                    .is_some_and(|fields| fields.contains_key("build_git_sha")),
            "authenticated service does not identify this installation",
        )?;
        let pinned = Pinned {
            installation: self,
            connection: path.to_owned(),
            stamp,
            record,
            identity: identity.clone(),
            original,
            binding: Arc::new(()),
        };
        pinned.check_files()?;
        Ok(pinned)
    }
}

pub struct Pinned<'a> {
    installation: &'a Installation,
    connection: PathBuf,
    stamp: Stamp,
    record: ConnectionInfo,
    identity: Value,
    pub original: Image,
    binding: Arc<()>,
}

impl Pinned<'_> {
    fn check_files(&self) -> Result<()> {
        require(
            Stamp::at(&self.connection)? == self.stamp
                && read_record(&self.connection)? == self.record
                && Stamp::at(&self.connection)? == self.stamp,
            "connection record changed",
        )?;
        require(
            Image::at(&self.installation.path)? == self.original,
            "installed image changed",
        )
    }

    pub async fn start(&self, mut command: Command, candidate: &Image) -> Result<Ck> {
        self.check_files()?;
        command.arg("--subc").arg(&self.connection).args([
            "daemon",
            "upgrade",
            "--in-place",
            "--staged-sha256",
            &candidate.digest,
        ]);
        let mut ck = Ck::start(command)?;
        ck.binding = Some(Arc::clone(&self.binding));
        Ok(ck)
    }

    pub async fn place(&self, ck: &mut Ck, approved: &Approval, candidate: &Path) -> Result<()> {
        require(
            ck.binding
                .as_ref()
                .is_some_and(|binding| Arc::ptr_eq(binding, &self.binding))
                && ck.approval.as_ref() == Some(approved)
                && !ck.placed,
            "no new approval on the pipe for this installation",
        )?;
        self.check_files()?;
        let described = describe(&self.record).await?;
        require(
            described["pid"] == self.record.pid
                && described["counters"]["daemon_identity"] == self.identity,
            "running service changed",
        )?;
        require(
            Image::at(candidate)?.digest == approved.executable_sha256,
            "staged candidate changed",
        )?;
        self.check_files()?;
        ck.waiting().await?;
        // The parent cannot inspect ck's authenticated socket. ck checks its
        // liveness and binding again before writing the commit frame.
        fs::rename(candidate, &self.installation.path)?;
        ck.placed = true;
        Ok(())
    }
}

fn read_record(path: &Path) -> Result<ConnectionInfo> {
    read_for_client(path).map_err(|_| io::Error::other("connection record is not usable"))
}

pub async fn describe(record: &ConnectionInfo) -> Result<Value> {
    timeout(READ_ONLY_BUDGET, async {
        let endpoint = record
            .endpoints
            .first()
            .ok_or_else(|| io::Error::other("missing endpoint"))?;
        let ip: IpAddr = endpoint.host.parse().map_err(io::Error::other)?;
        require(ip.is_loopback(), "first endpoint is not loopback")?;
        let mut stream = TcpStream::connect(SocketAddr::new(ip, endpoint.port)).await?;
        authenticate_client(&mut stream, record, READ_ONLY_BUDGET)
            .await
            .map_err(|_| io::Error::other("named service authentication failed"))?;
        let frame = Frame::build(
            FrameType::Request,
            Flags::new(false, Priority::Interactive, false),
            0,
            0,
            1,
            serde_json::to_vec(&json!({"op":"server.describe"}))?,
        )
        .unwrap();
        write_frame(&mut stream, &frame)
            .await
            .map_err(io::Error::other)?;
        let reply = read_frame(&mut stream)
            .await
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::other("connection closed before describe"))?;
        require(
            reply.header.ty == FrameType::Response
                && reply.header.channel == 0
                && reply.header.corr == 1,
            "invalid describe response",
        )?;
        let body: Value = serde_json::from_slice(&reply.body)?;
        require(body["op"] == "server.describe", "not a describe response")?;
        Ok(body)
    })
    .await?
}

pub fn isolated_command(program: &Path, root: &Path) -> Command {
    let mut command = Command::from(cortexkit_test_support::dev_command(program));
    command.env_clear().current_dir(root).kill_on_drop(true);
    for (name, dir) in [
        ("HOME", "home"),
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_DATA_HOME", "data"),
        ("XDG_CACHE_HOME", "cache"),
        ("XDG_STATE_HOME", "state"),
        ("XDG_RUNTIME_DIR", "run"),
        ("TMPDIR", "tmp"),
    ] {
        let path = root.join(dir);
        fs::create_dir_all(&path).unwrap();
        command.env(name, path);
    }
    command
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Approval {
    state: String,
    pub attempt_id: String,
    executable_sha256: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Terminal {
    state: String,
    pub phase: String,
    pub outcome: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub attempt_id: Option<String>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub reason: Option<String>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub detail: Option<String>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub serving: Option<String>,
}

impl Terminal {
    /// The contract's only permission to put the old files back.
    pub fn allows_undo(&self) -> bool {
        self.serving.as_deref() == Some("original")
    }

    pub fn checked(line: &[u8], status: Option<i32>, approved_id: Option<&str>) -> Result<Self> {
        require(line.ends_with(b"\n"), "truncated terminal output")?;
        let result: Self = serde_json::from_slice(line)?;
        let expected = match (result.phase.as_str(), result.outcome.as_str()) {
            ("prepare", "refused") => 3,
            ("prepare" | "placement" | "commit", "unknown") => 5,
            ("placement", "not_sent") => 6,
            ("commit", "rejected") => 7,
            ("handover" | "health", "failed") => 4,
            ("health", "upgraded") => 0,
            _ => return Err(io::Error::other("unknown staged result")),
        };
        require(
            result.state == "final"
                && result.attempt_id.as_deref() == approved_id
                && (result.phase == "prepare") == approved_id.is_none()
                && status == Some(expected)
                && if expected == 0 {
                    result.reason.is_none() && result.detail.is_none() && result.serving.is_none()
                } else {
                    result
                        .reason
                        .as_ref()
                        .is_some_and(|reason| !reason.trim().is_empty())
                        && matches!(
                            result.serving.as_deref(),
                            Some("original" | "candidate" | "other" | "unknown")
                        )
                },
            "inconsistent staged output and exit",
        )?;
        Ok(result)
    }
}

pub struct Ck {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
    approval: Option<Approval>,
    binding: Option<Arc<()>>,
    placed: bool,
    commit_attempted: bool,
}

impl Ck {
    pub fn start(mut command: Command) -> Result<Self> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let input = child.stdin.take();
        let output = BufReader::new(child.stdout.take().unwrap());
        Ok(Self {
            child,
            input,
            output,
            approval: None,
            binding: None,
            placed: false,
            commit_attempted: false,
        })
    }

    async fn line(&mut self) -> Result<Vec<u8>> {
        let mut line = Vec::new();
        self.read_line(&mut line).await?;
        Ok(line)
    }

    async fn read_line(&mut self, line: &mut Vec<u8>) -> Result<()> {
        (&mut self.output).take(512).read_until(b'\n', line).await?;
        require(
            !line.is_empty() && line.ends_with(b"\n"),
            "missing, overlong or truncated output",
        )
    }

    pub async fn approved(&mut self, digest: &str) -> Result<Approval> {
        require(self.approval.is_none(), "duplicate approval")?;
        let approval: Approval = serde_json::from_slice(&self.line().await?)?;
        require(
            approval.state == "approved"
                && approval.executable_sha256 == digest
                && approval.attempt_id.len() == 32
                && approval
                    .attempt_id
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "invalid approval",
        )?;
        self.approval = Some(approval.clone());
        Ok(approval)
    }

    pub async fn waiting(&mut self) -> Result<()> {
        require(
            self.child.try_wait()?.is_none() && self.input.is_some(),
            "ck process or input lost",
        )?;
        poll_fn(|cx| {
            let mut observed = std::pin::pin!(self.output.fill_buf());
            Poll::Ready(require(
                observed.as_mut().poll(cx).is_pending(),
                "ck output is already closed or has more data",
            ))
        })
        .await
    }

    pub async fn commit(&mut self) -> Result<()> {
        require(self.placed, "parent has not placed a candidate")?;
        self.waiting().await?;
        // Taking the writer before any write prevents a retry after ambiguity.
        let mut input = self.input.take().unwrap();
        self.commit_attempted = true;
        timeout(READ_ONLY_BUDGET, input.write_all(b"commit\n")).await??;
        Ok(())
    }

    pub async fn terminal(mut self) -> Result<Terminal> {
        // Abandon an unspent approval without putting a commit on stdin. Before
        // an approval, closing stdin would withdraw the prompt instead.
        if self.approval.is_some() {
            self.input = None;
        }
        self.unprompted_terminal().await
    }

    /// The final line of a ck that stops by itself. Stdin stays open.
    pub async fn unprompted_terminal(mut self) -> Result<Terminal> {
        self.read_terminal(&mut Vec::new()).await
    }

    // Not all binaries that use this fixture log process details on a timeout.
    #[allow(dead_code)]
    pub async fn terminal_within(
        mut self,
        wait: Duration,
        abandon_approval: bool,
        diagnose: impl FnOnce(Option<u32>, &[u8]) -> String,
    ) -> Result<Terminal> {
        if abandon_approval && self.approval.is_some() {
            self.input = None;
        }
        let mut line = Vec::new();
        match timeout(wait, self.read_terminal(&mut line)).await {
            Ok(result) => result,
            Err(_) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                diagnose(self.child.id(), &line),
            )),
        }
    }

    async fn read_terminal(&mut self, line: &mut Vec<u8>) -> Result<Terminal> {
        self.read_line(line).await?;
        require(
            self.output.fill_buf().await?.is_empty(),
            "unexpected output after final line",
        )?;
        let status = self.child.wait().await?;
        let terminal = Terminal::checked(
            line,
            status.code(),
            self.approval
                .as_ref()
                .map(|approval| approval.attempt_id.as_str()),
        )?;
        require(
            self.commit_attempted || matches!(terminal.phase.as_str(), "prepare" | "placement"),
            "commit result without a parent commit write",
        )?;
        Ok(terminal)
    }
}
