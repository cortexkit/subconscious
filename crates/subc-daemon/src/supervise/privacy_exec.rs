use super::*;

/// How long a started program may take to become the module before the launch is
/// ended and tried again. macOS can hold the first start of a program while it
/// checks the file, and a busy test machine has taken longer than a product
/// launch may, so this crate's own tests wait longer.
#[cfg(all(target_os = "macos", not(test)))]
const EXEC_DEADLINE: Duration = Duration::from_secs(5);
#[cfg(all(target_os = "macos", test))]
pub(crate) const EXEC_DEADLINE: Duration = Duration::from_secs(30);

#[cfg(target_os = "macos")]
pub(super) struct PrivacyExec {
    content_check: Option<tokio::task::JoinHandle<ContentCheck>>,
    gated: bool,
    pub(super) admission_binding: Option<ProgramBindingPublication>,
    pub(super) reader: tokio::io::unix::AsyncFd<std::io::PipeReader>,
    pub(super) deadline: tokio::time::Instant,
    pub(super) expected: Option<subc_os::FileIdentity>,
    trampoline: Option<subc_os::FileIdentity>,
    pub(super) signature: Option<Arc<subc_os::privacy_identity::SuspendedSignature>>,
    origin: Option<OriginImageCheck>,
    setup_capture: Option<Arc<SetupCapture>>,
    pub(super) origin_publication: Option<super::running_image::ProofPublication>,
    module_id: String,
    #[cfg(test)]
    confirmation_pause: Option<(String, Option<tokio::net::TcpStream>)>,
    #[cfg(test)]
    pub(super) image_probe: Option<fn(u32) -> Option<subc_os::Observation>>,
    #[cfg(test)]
    image_read_delay: Option<Duration>,
}

#[cfg(target_os = "macos")]
type ContentCheck = Result<OriginCheck, crate::config_gate::GateError>;

/// Whether the child runs the file whose hash names its origin, and the image
/// for the setup surface.
#[cfg(target_os = "macos")]
type OriginCheck = (bool, Option<super::SetupMainImage>);

#[cfg(target_os = "macos")]
struct SetupCapture {
    file: std::fs::File,
    path: PathBuf,
    image: super::SetupMainImage,
}

#[cfg(target_os = "macos")]
impl SetupCapture {
    fn new(binding: &SpawnProgramBinding) -> Option<Self> {
        use super::{FileStamp, SetupMainImage};
        use crate::spawn_authority::CapturedProgram;

        let file = binding._file.try_clone().ok()?;
        let stamp = FileStamp::read(&file)?;
        if stamp.identity != binding.identity {
            return None;
        }
        let program =
            CapturedProgram::read(&binding.path, &binding.resolved, &file, stamp.identity).ok()?;
        let capture = Self {
            file,
            path: binding.resolved.clone(),
            image: SetupMainImage {
                stamp,
                sha256: program.sha256,
            },
        };
        capture.unchanged().then_some(capture)
    }

    fn unchanged(&self) -> bool {
        self.image.stamp.unchanged(&self.file)
            && subc_os::open_regular_nofollow(&self.path)
                .is_ok_and(|file| self.image.stamp.unchanged(&file))
    }
}

#[cfg(target_os = "macos")]
pub(super) struct OriginImageCheck {
    file: Arc<std::fs::File>,
    stamp: super::running_image::FileStamp,
    path: PathBuf,
    path_agreed_at_launch: bool,
    task: Option<tokio::task::JoinHandle<OriginCheck>>,
    #[cfg(test)]
    pub(super) force_failure: bool,
}

#[cfg(target_os = "macos")]
impl OriginImageCheck {
    pub(super) fn new(
        file: &std::fs::File,
        stamp: super::running_image::FileStamp,
        path: &std::path::Path,
    ) -> io::Result<Self> {
        Ok(Self {
            file: Arc::new(file.try_clone()?),
            stamp,
            path: path.into(),
            path_agreed_at_launch: false,
            task: None,
            #[cfg(test)]
            force_failure: false,
        })
    }
}

#[cfg(all(test, target_os = "macos"))]
pub(crate) fn test_privacy_trampoline() -> PathBuf {
    // The fixture bin lives in the profile folder the unit-test executable was
    // built into. This honors custom CARGO_TARGET_DIR too.
    let path = cortexkit_test_support::cargo_profile_bin("privacy-trampoline-fixture");
    // Without the fixture every macOS spawn is refused, and the tests that
    // spawn fail later as a module in state Failed, which names the wrong
    // cause. `cargo test -p subc-daemon --lib` alone does not build it.
    assert!(
        path.exists(),
        "privacy-trampoline-fixture not built at {}: run `cargo build -p subc-daemon \
         --bins --features test-support` or `cargo test -p subc-daemon` first",
        path.display()
    );
    path
}

#[cfg(target_os = "macos")]
pub(super) fn probe_privacy_trampoline(path: &std::path::Path) -> Result<(), String> {
    use std::io::Read;
    let mut probe = subc_os::child_spawn::spawn(
        std::process::Command::new(path)
            .args(["__disclaim-exec", "--probe-suspended"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    )
    .map_err(|error| {
        format!(
            "privacy trampoline probe failed for {}: {error}",
            path.display()
        )
    })?;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let status = loop {
        match probe.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5))
            }
            result => {
                let _ = probe.kill();
                let _ = probe.wait();
                return Err(format!(
                    "privacy trampoline probe failed or timed out for {}: {result:?}",
                    path.display()
                ));
            }
        }
    };
    let mut answer = String::new();
    if let Some(stdout) = probe.stdout.take() {
        let _ = stdout.take(256).read_to_string(&mut answer);
    }
    if status.success() && answer.trim() == subc_os::privacy_identity::SUSPENDED_TRAMPOLINE_PROBE {
        return Ok(());
    }
    let mut diagnostic = String::new();
    if let Some(stderr) = probe.stderr.take() {
        let _ = stderr.take(1024).read_to_string(&mut diagnostic);
    }
    let cause = diagnostic
        .trim()
        .strip_prefix("ck-subc: own privacy identity refused: ")
        .unwrap_or("binary does not implement the privacy trampoline protocol");
    Err(format!(
        "{cause}: probe of {} exited {status}",
        path.display()
    ))
}

/// Whether `path` is on a disk other than the Mac's own. A program that answers
/// for itself has no permission to read there until the person gives it.
#[cfg(all(target_os = "macos", any(test, feature = "test-support")))]
fn on_other_volume(path: &std::path::Path) -> bool {
    path.canonicalize()
        .unwrap_or_else(|_| path.to_owned())
        .starts_with("/Volumes")
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn only_programs_on_another_disk_are_refused_in_tests() {
    use std::path::Path;
    assert!(on_other_volume(Path::new(
        "/Volumes/Another disk/target/module"
    )));
    assert!(!on_other_volume(&std::env::current_exe().unwrap()));
    assert!(!on_other_volume(Path::new("/bin/sh")));
    // macOS links its own disk here as well.
    let own = std::fs::read_dir("/Volumes")
        .unwrap()
        .flatten()
        .find(|entry| {
            std::fs::read_link(entry.path()).is_ok_and(|target| target == Path::new("/"))
        });
    if let Some(own) = own {
        assert!(!on_other_volume(&own.path().join("bin/sh")));
    }
}

#[cfg(target_os = "macos")]
pub(super) fn privacy_command(
    spec: &ModuleSpec,
    binding: &SpawnProgramBinding,
    roster: &ChildRoster,
    gated: bool,
    origin: Option<OriginImageCheck>,
) -> Result<
    (
        Command,
        Option<PrivacyExec>,
        subc_os::privacy_identity::ExecAcknowledgement,
    ),
    SuperviseError,
> {
    let failure = |cause: String| {
        warn!(module_id = %spec.module_id, %cause, "privacy identity trampoline refused module spawn");
        SuperviseError::Spawn {
            program: spec.program.clone(),
            source: io::Error::other(cause),
            cgroup_path: None,
        }
    };
    let trampoline = roster.privacy_trampoline().map_err(failure)?;
    #[cfg(any(test, feature = "test-support"))]
    if let Some(path) = [&binding.path, &trampoline]
        .into_iter()
        .find(|path| on_other_volume(path))
    {
        return Err(failure(format!(
            "tests must not start {} from another disk: macOS would ask the person about it, and every program that CortexKit starts on this Mac waits for the answer; build in a folder on the Mac's own disk",
            path.display()
        )));
    }
    let expected = Some(binding.identity);
    let trampoline_image = subc_os::file_identity(&trampoline);
    let signature = if gated || origin.is_some() {
        match subc_os::privacy_identity::SuspendedSignature::capture(&binding._file, &binding.path)
        {
            Ok(signature) => Some(Arc::new(signature)),
            Err(error) if gated => return Err(failure(error.to_string())),
            Err(_) => None,
        }
    } else {
        None
    };
    if expected == trampoline_image {
        return Err(failure(
            "privacy identity module executable is missing or is the trampoline itself".to_string(),
        ));
    }
    let (reader, ack) = subc_os::privacy_identity::ExecAcknowledgement::pipe()
        .map_err(|error| failure(error.to_string()))?;
    let reader =
        tokio::io::unix::AsyncFd::new(reader).map_err(|error| failure(error.to_string()))?;
    // Reuse the suspended acknowledgement when the launch already requires it.
    // A missing setup witness never changes how the child is launched or admitted.
    let setup_capture = (spec.module_id == "cerebellum"
        && spec.protocol == ModuleProtocol::Subc
        && spec.script.is_none()
        && (gated || origin.is_some()))
    .then(|| SetupCapture::new(binding).map(Arc::new))
    .flatten();
    let mut command = Command::new(&trampoline);
    command
        .arg(if gated || origin.is_some() {
            "__disclaim-exec-suspended"
        } else {
            "__disclaim-exec"
        })
        .arg(ack.fd().to_string())
        .arg(&binding.path);
    Ok((
        command,
        Some(PrivacyExec {
            gated,
            admission_binding: None,
            content_check: None,
            reader,
            deadline: tokio::time::Instant::now() + EXEC_DEADLINE,
            expected,
            trampoline: trampoline_image,
            signature,
            origin,
            setup_capture,
            origin_publication: None,
            module_id: spec.module_id.clone(),
            #[cfg(test)]
            image_probe: None,
            #[cfg(test)]
            image_read_delay: spec
                .env
                .iter()
                .find(|(key, _)| key == "SUBC_TEST_PRIVACY_IMAGE_DELAY_MS")
                .map(|(_, millis)| Duration::from_millis(millis.parse().unwrap())),
            #[cfg(test)]
            confirmation_pause: spec
                .env
                .iter()
                .find(|(key, _)| key == "SUBC_TEST_BEFORE_EXEC_CONFIRM")
                .map(|(_, address)| (address.clone(), None)),
        }),
        ack,
    ))
}

#[cfg(target_os = "macos")]
impl PrivacyExec {
    pub(super) fn checks_origin(&self) -> bool {
        self.origin.is_some()
    }

    pub(super) fn origin_launching(&mut self) {
        if let Some(origin) = &mut self.origin {
            origin.path_agreed_at_launch = origin.stamp.path_agrees(&origin.path);
        }
    }

    #[cfg(all(test, feature = "test-support"))]
    pub(super) fn force_origin_failure(&mut self) {
        self.origin
            .as_mut()
            .expect("suspended image proof")
            .force_failure = true;
    }

    async fn read_acknowledgement(&self) -> io::Result<Vec<u8>> {
        let mut record = Vec::new();
        loop {
            let mut ready = self.reader.readable().await?;
            let read = ready.try_io(|reader| {
                use std::io::Read;
                let mut reader = reader.get_ref();
                let mut buffer = [0u8; 256];
                reader.read(&mut buffer).map(|count| (count, buffer))
            });
            match read {
                Ok(Ok((0, _))) => return Ok(record),
                Ok(Ok((count, buffer))) => {
                    if record.len() + count > 1024 {
                        return Err(io::Error::other("privacy exec refusal record is too long"));
                    }
                    record.extend_from_slice(&buffer[..count]);
                }
                Ok(Err(error)) => return Err(error),
                Err(_) => continue,
            }
        }
    }

    /// Check the trampoline acknowledgement and post-exec image without
    /// publishing a registration or consuming the group leader's exit status.
    pub(super) async fn confirm_manifest_child(
        &self,
        pid: u32,
        roster: &ChildRoster,
        check_files: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        use subc_os::privacy_identity::SuspendedSignature;
        let record = tokio::time::timeout_at(self.deadline, self.read_acknowledgement()).await??;
        if !record.is_empty() {
            return Err(io::Error::other(exec_refusal(&record).to_owned()));
        }
        if !self.gated {
            loop {
                if subc_os::child_exit::observe(pid)?.is_some() {
                    return Ok(());
                }
                if let Some(image) = observe_spawned_image(pid).and_then(|image| image.executable) {
                    // Shell scripts and programs that re-exec may not have
                    // the identity of the original path, just as on launch.
                    return if Some(image) == self.trampoline {
                        Err(io::Error::other(
                            "privacy identity trampoline did not exec the probe",
                        ))
                    } else {
                        Ok(())
                    };
                }
                if tokio::time::Instant::now() >= self.deadline {
                    return Err(io::Error::other("manifest executable remained unreadable"));
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        while !SuspendedSignature::is_suspended(pid)? {
            if roster.catalog_probes_cancelled()
                || tokio::time::Instant::now() >= self.deadline
                || subc_os::child_exit::observe(pid)?.is_some()
            {
                return Err(io::Error::other("probe did not reach its suspended image"));
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let image = observe_spawned_image(pid).and_then(|image| image.executable);
        if image.is_none() || image == self.trampoline || image != self.expected {
            return Err(io::Error::other(
                "suspended manifest executable differs from the approved image",
            ));
        }
        let signature = self
            .signature
            .as_ref()
            .ok_or_else(|| io::Error::other("missing manifest signature witness"))?;
        signature.verify(pid)?;
        check_files()?;
        if roster.catalog_probes_cancelled() {
            return Err(io::Error::other("manifest probe cancelled"));
        }
        signature.resume(pid)
    }
}

#[cfg(target_os = "macos")]
fn exec_refusal(record: &[u8]) -> &str {
    std::str::from_utf8(record)
        .ok()
        .and_then(|record| {
            record
                .trim()
                .strip_prefix(subc_os::privacy_identity::EXEC_REFUSAL_TAG)
        })
        .filter(|cause| !cause.is_empty())
        .unwrap_or("invalid privacy exec refusal record")
}

impl SupervisedChild {
    #[cfg(target_os = "macos")]
    pub(super) async fn confirm_privacy_exec(&mut self) {
        if self.privacy_exec.as_ref().is_some_and(|pending| {
            pending
                .origin
                .as_ref()
                .is_some_and(|origin| origin.task.is_some())
        }) {
            self.finish_origin_check().await;
            return;
        }
        if self
            .privacy_exec
            .as_ref()
            .is_some_and(|pending| pending.content_check.is_some())
        {
            self.finish_privacy_content_check().await;
            return;
        }
        let Some(pending) = &mut self.privacy_exec else {
            return;
        };
        let result =
            tokio::time::timeout_at(pending.deadline, pending.read_acknowledgement()).await;
        #[cfg(test)]
        let result = if let Some((address, stream)) = &mut pending.confirmation_pause {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            if stream.is_none() {
                *stream = Some(
                    tokio::net::TcpStream::connect(address.as_str())
                        .await
                        .unwrap(),
                );
                stream.as_mut().unwrap().write_all(b"R").await.unwrap();
                stream
                    .as_mut()
                    .unwrap()
                    .write_all(&self.pid.to_ne_bytes())
                    .await
                    .unwrap();
            }
            let mut reply = [0];
            stream
                .as_mut()
                .unwrap()
                .read_exact(&mut reply)
                .await
                .unwrap();
            pending.confirmation_pause = None;
            if &reply == b"F" {
                Ok(Err(io::Error::other("injected late exec refusal")))
            } else {
                assert_eq!(&reply, b"X");
                result
            }
        } else {
            result
        };
        // Keep the reader in self across await: select cancellation must not
        // discard the handshake or reset its original deadline.
        // Use try_wait so a child reaped during confirmation has its program
        // binding retired before another command can use its nonce.
        let waited = if matches!(&result, Ok(Ok(record)) if record.is_empty()) {
            Some(self.try_wait())
        } else {
            None
        };
        let pending = self.privacy_exec.as_ref().expect("pending exec");
        // With settings approval on, the content check below proves the origin
        // too, because it alone decides whether the module may go on.
        if pending.checks_origin()
            && !pending.gated
            && matches!(&result, Ok(Ok(record)) if record.is_empty())
        {
            if matches!(waited, Some(Ok(None))) {
                self.check_suspended_origin().await;
            } else {
                self.finish_privacy_exec(None, None, false);
            }
            return;
        }
        let cause = match result {
            Err(_) => Some(format!(
                "privacy identity trampoline did not exec within {}s",
                EXEC_DEADLINE.as_secs()
            )),
            Ok(Err(error)) => Some(format!(
                "privacy identity exec acknowledgement failed: {error}"
            )),
            Ok(Ok(record)) if !record.is_empty() => Some(exec_refusal(&record).to_owned()),
            Ok(Ok(_)) if !pending.gated => match waited.expect("exec EOF checked child") {
                Ok(Some(_)) => None,
                Err(error) => Some(format!("privacy identity trampoline wait failed: {error}")),
                Ok(None) => {
                    #[cfg(test)]
                    if let Some(delay) = pending.image_read_delay {
                        tokio::time::sleep(delay).await;
                    }
                    let image = observe_spawned_image(self.pid);
                    #[cfg(test)]
                    let image = pending.image_probe.map_or(image, |probe| probe(self.pid));
                    // An unstamped module can re-exec before we wake to read its
                    // image. Only the trampoline image proves exec never happened;
                    // retain the observed image for later orphan identification.
                    if let Some(image) = image.filter(|image| {
                        image.executable.is_some() && image.executable != pending.trampoline
                    }) {
                        match self
                            .roster_guard
                            .as_ref()
                            .map(|guard| guard.confirm_executable(image))
                            .transpose()
                        {
                            Err(error) => Some(format!(
                                "could not durably record confirmed module image: {error}"
                            )),
                            Ok(_) => {
                                let _ = self.report_ready.set(());
                                None
                            }
                        }
                    } else if image.is_none()
                        || image.is_some_and(|image| image.executable.is_none())
                    {
                        // Empty EOF acknowledged exec. An image disappearing
                        // during observation is an ordinary module exit.
                        match tokio::time::timeout_at(pending.deadline, self.child.wait()).await {
                            Ok(result) => {
                                self.retire_registration();
                                self.registration_channel.take();
                                if let Some(binding) = &self._program_binding {
                                    binding.retire();
                                }
                                result.err().map(|error| format!("privacy identity trampoline wait failed: {error}"))
                            }
                            Err(_) => Some(format!("privacy identity module executable remained unreadable until the {}s exec deadline", EXEC_DEADLINE.as_secs())),
                        }
                    } else {
                        Some("privacy identity trampoline did not exec the module".to_string())
                    }
                }
            },
            Ok(Ok(_)) => match waited.expect("exec EOF checked child") {
                Ok(Some(_)) => {
                    Some("privacy identity target exited before suspended admission".to_string())
                }
                Err(error) => Some(format!("privacy identity trampoline wait failed: {error}")),
                Ok(None) => {
                    // CLOEXEC closes the ack just before the kernel reports the
                    // suspended target. EOF alone must never admit a running image.
                    let stopped = tokio::time::timeout_at(pending.deadline, async {
                        loop {
                            if subc_os::privacy_identity::SuspendedSignature::is_suspended(
                                self.pid,
                            )? {
                                return Ok::<_, io::Error>(());
                            }
                            tokio::time::sleep(Duration::from_millis(1)).await;
                        }
                    })
                    .await;
                    match stopped {
                        Err(_) => Some(format!(
                            "privacy identity target was not suspended within {}s",
                            EXEC_DEADLINE.as_secs()
                        )),
                        Ok(Err(error)) => Some(format!(
                            "privacy identity suspended target unavailable: {error}"
                        )),
                        Ok(Ok(())) => {
                            let image = observe_spawned_image(self.pid);
                            if image.is_some_and(|image| {
                                image.executable.is_some()
                                    && image.executable != pending.trampoline
                                    && image.executable == pending.expected
                            }) {
                                None
                            } else {
                                Some("privacy identity trampoline executable mismatch: expected the suspended module program".to_string())
                            }
                        }
                    }
                }
            },
        };
        #[cfg(test)]
        if let Some(binding) = &self._program_binding {
            binding.pause_after_wait_for_test().await;
        }
        if cause.is_none() && pending.gated {
            let publication = pending.admission_binding.clone();
            let live = self.live_program_binding.clone();
            let signature = Arc::clone(pending.signature.as_ref().expect("gated signature"));
            let pid = self.pid;
            let gated = pending.gated;
            let setup_capture = pending.setup_capture.clone();
            let origin = pending
                .origin
                .as_ref()
                .filter(|origin| origin.path_agreed_at_launch);
            #[cfg(test)]
            let origin = origin.filter(|origin| !origin.force_failure);
            let origin = origin
                .map(|origin| (origin.stamp, origin.file.clone(), origin.path.clone()))
                .zip(self.process_identity);
            self.privacy_exec
                .as_mut()
                .expect("pending exec")
                .content_check = Some(tokio::task::spawn_blocking(move || {
                signature.verify(pid).map_err(|error| {
                    crate::config_gate::GateError::new("program_refused", error)
                })?;
                if !gated {
                    return Ok((false, None));
                }
                match (publication, live) {
                    (Some(publication), _) => publication.verify(),
                    (None, Some(live)) => live.check(),
                    _ => Err(crate::config_gate::GateError::new(
                        "config_delivery_deferred",
                        "live program witness is unavailable",
                    )),
                }?;
                let proven = origin.is_some_and(|((stamp, file, path), birth)| {
                    super::running_image::observe_birth(birth, subc_os::start_time, || {
                        signature.verify(pid).is_ok()
                            && stamp.unchanged(&file)
                            && stamp.path_agrees(&path)
                    })
                });
                let setup = setup_capture
                    .filter(|capture| capture.unchanged())
                    .map(|capture| capture.image);
                Ok((proven, setup))
            }));
            self.finish_privacy_content_check().await;
        } else {
            self.finish_privacy_exec(cause, None, false);
        }
    }

    #[cfg(target_os = "macos")]
    async fn check_suspended_origin(&mut self) {
        use subc_os::privacy_identity::SuspendedSignature;
        let pending = self.privacy_exec.as_mut().expect("pending exec");
        let pid = self.pid;
        let stopped = tokio::time::timeout_at(pending.deadline, async {
            loop {
                if SuspendedSignature::is_suspended(pid)? {
                    return Ok::<_, io::Error>(());
                }
                if subc_os::child_exit::observe(pid)?.is_some() {
                    return Err(io::Error::other(
                        "target exited before suspended observation",
                    ));
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
        if matches!(stopped, Ok(Ok(()))) {
            let origin = pending.origin.as_mut().expect("suspended image proof");
            let proof = pending
                .signature
                .clone()
                .zip(self.process_identity)
                .filter(|_| origin.path_agreed_at_launch);
            #[cfg(test)]
            let proof = proof.filter(|_| !origin.force_failure);
            if let Some((signature, birth)) = proof {
                let stamp = origin.stamp;
                let file = origin.file.clone();
                let path = origin.path.clone();
                let setup_capture = pending.setup_capture.clone();
                origin.task = Some(tokio::task::spawn_blocking(move || {
                    let verified =
                        super::running_image::observe_birth(birth, subc_os::start_time, || {
                            signature.verify(pid).is_ok()
                                && stamp.unchanged(&file)
                                && stamp.path_agrees(&path)
                        });
                    let setup = setup_capture
                        .filter(|capture| verified && capture.unchanged())
                        .map(|capture| capture.image);
                    (verified, setup)
                }));
                self.finish_origin_check().await;
                return;
            }
        }
        self.resume_after_origin_check(false, None);
    }

    #[cfg(target_os = "macos")]
    async fn finish_origin_check(&mut self) {
        let pending = self.privacy_exec.as_mut().expect("pending exec");
        let task = pending
            .origin
            .as_mut()
            .and_then(|origin| origin.task.as_mut())
            .expect("origin verification task");
        let (verified, setup) = tokio::time::timeout_at(pending.deadline, task)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
        self.resume_after_origin_check(verified, setup);
    }

    #[cfg(target_os = "macos")]
    fn resume_after_origin_check(&mut self, verified: bool, setup: Option<super::SetupMainImage>) {
        let pending = self.privacy_exec.as_mut().expect("pending exec");
        let origin = pending.origin.as_ref().expect("suspended image proof");
        let birth = self
            .process_identity
            .filter(|birth| verified && subc_os::start_time(self.pid) == Some(birth.start_time));
        if let (Some(birth), Some(guard)) = (birth, &self.roster_guard) {
            if let Err(error) = guard.confirm_executable(subc_os::Observation {
                start_time: birth.start_time,
                executable: Some(origin.stamp.identity),
            }) {
                warn!(module_id = %pending.module_id, %error, "could not record suspended executable for orphan recovery");
            }
        }
        // The supervisor still owns the unreaped child. A failed proof must
        // not strand it suspended or turn advisory verification into admission.
        let resumed = if matches!(subc_os::child_exit::observe(self.pid), Ok(None)) {
            let pid = rustix::process::Pid::from_raw(self.pid as i32).expect("owned child PID");
            rustix::process::kill_process(pid, rustix::process::Signal::CONT).is_ok()
        } else {
            false
        };
        if resumed {
            let _ = self.report_ready.set(());
        }
        let publication = pending.origin_publication.take();
        let live = matches!(self.try_wait(), Ok(None));
        if let Some(publication) = publication {
            publication.finish(birth.is_some() && resumed && live);
        }
        self.finish_privacy_exec(
            None,
            setup.filter(|_| birth.is_some() && resumed && live),
            false,
        );
    }

    #[cfg(target_os = "macos")]
    async fn finish_privacy_content_check(&mut self) {
        let result = self
            .privacy_exec
            .as_mut()
            .expect("pending exec")
            .content_check
            .as_mut()
            .expect("pending content check")
            .await;
        let (cause, (proven, setup)) = match result {
            Ok(Ok(checked)) => (None, checked),
            Ok(Err(error)) => (
                Some(format!("{}: {}", error.code, error.detail)),
                (false, None),
            ),
            Err(error) => (
                Some(format!(
                    "config_delivery_deferred: content check stopped: {error}"
                )),
                (false, None),
            ),
        };
        self.finish_privacy_exec(cause, setup, proven);
    }

    #[cfg(target_os = "macos")]
    fn finish_privacy_exec(
        &mut self,
        mut cause: Option<String>,
        setup: Option<super::SetupMainImage>,
        origin_proven: bool,
    ) {
        let mut pending = self.privacy_exec.take().expect("pending exec");
        if cause.is_none() && pending.gated {
            let admission = (|| -> io::Result<()> {
                let image = observe_spawned_image(self.pid)
                    .filter(|image| image.executable == pending.expected)
                    .ok_or_else(|| io::Error::other("suspended executable mismatch"))?;
                if let Some(guard) = &self.roster_guard {
                    guard.confirm_executable(image)?;
                }
                pending
                    .signature
                    .as_ref()
                    .expect("gated signature")
                    .resume(self.pid)?;
                let _ = self.report_ready.set(());
                info!(module_id = %pending.module_id, pid = self.pid,
                    "verified suspended module resumed with own privacy identity");
                Ok(())
            })();
            if let Err(error) = admission {
                cause = Some(format!("program_refused: {error}"));
            }
        }
        if let Some(publication) = pending.origin_publication.take() {
            publication.finish(origin_proven && cause.is_none());
        }
        if cause.is_some() {
            if let Some(spawn) = &self.registration_spawn {
                spawn.refuse();
            }
            if let Some(binding) = &mut pending.admission_binding {
                binding.reject();
            }
        } else if let Some(spawn) = &self.registration_spawn {
            if let Some(image) = setup {
                spawn.authority.record_setup_image(image);
            }
            spawn.ready();
        }
        // Exec confirmation describes launch success, not roster retirement.
        // Keep even a reaped child recorded until its terminal history exists.
        self.exec.0.finish(if cause.is_some() {
            crate::activity::ExecState::Refused
        } else {
            crate::activity::ExecState::CommittedExec
        });
        if let Some(cause) = cause {
            warn!(module_id = %pending.module_id, pid = self.pid, %cause, "privacy identity trampoline refused module spawn");
            self.spawn_failure = Some(
                if pending.gated
                    && (cause.contains("executable mismatch")
                        || cause.starts_with("program_refused:"))
                {
                    format!("program_refused: {cause}")
                } else if pending.gated {
                    format!("config_delivery_deferred: {cause}")
                } else {
                    cause
                },
            );
            // No resume signal is sent on failure; kill the entire fresh group
            // even if a faulty trampoline did not honor the suspended protocol.
            let _ = self.start_admission_kill();
        }
    }
}

impl Supervisor {
    /// Verify the trampoline once when configured. Missing private OS support
    /// refuses every macOS launch by name but does not stop the daemon's control
    /// server. Embedders must explicitly provide a binary with the subc-os hidden
    /// entry point; the library must not exec an arbitrary hosting program.
    pub fn with_privacy_trampoline(self, path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        #[cfg(target_os = "macos")]
        {
            let result = probe_privacy_trampoline(&path).map(|()| path);
            if let Err(cause) = &result {
                error!(%cause, "macOS privacy identity unavailable; supervised launches will refuse");
            }
            self.child_roster.set_privacy_trampoline(result);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = path;
        self
    }
}
